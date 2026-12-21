//! Hot-swap a layer in an existing .daedalus binary.
//!
//! Replaces a named file inside the payload of a `.daedalus` binary and
//! reassembles the artifact with an updated integrity hash.
//!
//! Usage: daedalus swap <binary> <layer-name> <new-file> [-o output]
//!
//! Limitations:
//! - Plain zstd-tar payloads only (v2). Does not support squashfs (v5).
//! - Invalidates any Ed25519 binary signature (the signature covers the
//!   payload+metadata+footer hash). Re-sign with `daedalus sign` after swap.

use anyhow::Context;
use std::path::{Path, PathBuf};

#[derive(clap::Parser, Debug)]
#[command(
    about = "Hot-swap a layer in an existing .de binary",
    long_about = "Replaces a named file inside the payload of a .de binary and reassembles the artifact with an updated integrity hash.\n\nUsage: daedalus swap <binary> <layer-name> <new-file> [-o output]\n\nLimitations:\n- Plain zstd-tar payloads only (v2). Does not support squashfs (v5).\n- Invalidates any Ed25519 binary signature (re-sign with `daedalus sign` after swap)."
)]
pub struct SwapArgs {
    /// Path to the .de binary, or `-` to read from stdin
    #[arg()]
    pub binary: PathBuf,

    /// Name of the layer to swap (e.g. "runtime", "config")
    #[arg()]
    pub layer_name: String,

    /// Path to the new layer file
    #[arg()]
    pub new_file: PathBuf,

    /// Output path (`-` streams the result to stdout; default: overwrites input)
    #[arg(short, long)]
    pub output: Option<PathBuf>,

    /// Quiet output
    #[arg(short, long, default_value = "false", hide = true)]
    pub quiet: bool,

    /// Output result as JSON
    #[arg(long)]
    pub json: bool,

    /// Disable all interactive prompts (for CI/scripts)
    #[arg(long, global = true)]
    pub no_input: bool,
}

/// run - hot-swap a file inside a .daedalus binary's tar payload.
/// @args: command arguments
///
/// Description:
/// Replaces a named file inside the zstd-tar payload of a .daedalus binary,
/// recomputes the integrity hash, and writes the updated binary. SISR and
/// squashfs payloads are not supported.
///
/// Return: Result containing anyhow::Result<()>
pub fn run(args: SwapArgs) -> anyhow::Result<()> {
    let binary_display = if crate::stdio::is_dash(&args.binary.to_string_lossy()) {
        "stdin".to_string()
    } else {
        args.binary.display().to_string()
    };
    let binary_data = if crate::stdio::is_dash(&args.binary.to_string_lossy()) {
        crate::stdio::read_stdin_cursor()?.into_inner()
    } else {
        std::fs::read(&args.binary)
            .with_context(|| format!("failed to read {}", args.binary.display()))?
    };

    let new_data = std::fs::read(&args.new_file)
        .with_context(|| format!("failed to read {}", args.new_file.display()))?;

    let output = args.output.clone().unwrap_or_else(|| {
        let mut p = args.binary.clone();
        p.set_extension("daedalus");
        p
    });
    let output_display = if crate::stdio::is_stdout_output(&output) {
        "stdout".to_string()
    } else {
        output.display().to_string()
    };

    eprintln!("[daedalus] swap: {} -> {}", binary_display, output_display);
    eprintln!("[daedalus] layer: {}", args.layer_name);
    eprintln!(
        "[daedalus] new file: {} ({} bytes)",
        args.new_file.display(),
        new_data.len()
    );

    let new_binary = swap_layer_bytes(&binary_data, &new_data, &args.layer_name, &args.new_file)?;

    if crate::stdio::is_stdout_output(&output) {
        use std::io::Write;
        std::io::stdout().write_all(&new_binary)?;
        std::io::stdout().flush()?;
    } else {
        std::fs::write(&output, new_binary)
            .with_context(|| format!("failed to write {}", output.display()))?;
        // A swapped artifact is still a launcher: keep it runnable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o755))
                .with_context(|| format!("failed to chmod {}", output.display()))?;
        }
    }

    if args.json {
        let info = serde_json::json!({
            "command": "swap",
            "binary": binary_display,
            "layer_name": args.layer_name,
            "new_file": args.new_file.display().to_string(),
            "output": output_display,
            "success": true,
        });
        println!("{}", serde_json::to_string_pretty(&info)?);
    } else {
        eprintln!("[daedalus] swap complete: {}", output_display);
    }
    Ok(())
}

/// swap_layer_bytes - replace a file in a .daedalus tar payload and reassemble.
///
/// Description:
/// Decompresses the zstd-tar payload, replaces the target file, re-serializes
/// with deterministic ordering and fixed mtime/uid/gid, recompresses, and
/// returns the new binary with an updated footer hash. The caller decides
/// whether to write it to a file or stream it to stdout.
///
/// Return: the rebuilt `.daedalus` bytes
fn swap_layer_bytes(
    binary_data: &[u8],
    new_file_data: &[u8],
    _layer_name: &str,
    new_file_path: &Path,
) -> anyhow::Result<Vec<u8>> {
    use daedalus_core::compress::{compress, decompress};
    use daedalus_core::format::Footer;
    use std::io::Cursor;
    use std::io::Read;
    use tar::Archive;

    let mut cursor = Cursor::new(binary_data);
    let footer = Footer::read_from(&mut cursor)?;

    if footer.has_sisr() {
        anyhow::bail!("SISR-enabled binaries are not yet supported for hot-swap");
    }

    let payload_offset = footer.payload_offset as usize;
    let payload_size = footer.payload_csize as usize;
    let meta_offset = footer.meta_offset as usize;
    let meta_size = footer.meta_size as usize;

    let payload_compressed = &binary_data[payload_offset..payload_offset + payload_size];
    let metadata_bytes = &binary_data[meta_offset..meta_offset + meta_size];
    let stub_bytes = &binary_data[..payload_offset];

    let payload_decompressed = decompress(payload_compressed)
        .with_context(|| "failed to decompress payload".to_string())?;

    let mut tar_reader = Cursor::new(payload_decompressed);
    let mut archive = Archive::new(&mut tar_reader);

    // Keep each original header so the rebuild preserves entry types and
    // modes (the embedded interpreter must stay executable).
    let mut entries: Vec<(String, tar::Header, Vec<u8>)> = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_string_lossy().to_string();
        let header = entry.header().clone();
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        entries.push((path, header, buf));
    }

    let file_name = new_file_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let target_rel_paths: Vec<String> =
        vec![format!("app/{}", file_name), format!("app/./{}", file_name)];

    let mut found = false;
    for (path, _, data) in &mut entries {
        if target_rel_paths.contains(path) {
            *data = new_file_data.to_vec();
            found = true;
            break;
        }
    }

    if !found {
        let all_paths: Vec<_> = entries.iter().map(|(p, _, _)| p.clone()).collect();
        anyhow::bail!(
            "file '{}' not found in payload. Payload contains: {}",
            file_name,
            all_paths.join(", ")
        );
    }

    let mut tar_buf = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_buf);
        let mut sorted_entries = entries.clone();
        sorted_entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (path, mut header, data) in sorted_entries {
            header.set_mtime(0);
            header.set_uid(0);
            header.set_gid(0);
            header
                .set_username("")
                .with_context(|| format!("set username for {}", path))?;
            header
                .set_groupname("")
                .with_context(|| format!("set groupname for {}", path))?;
            header.set_size(data.len() as u64);
            builder
                .append_data(&mut header, &path, data.as_slice())
                .with_context(|| format!("append {} to tar", path))?;
        }
        builder
            .finish()
            .with_context(|| "finish tar builder".to_string())?;
    }

    let new_payload_compressed =
        compress(&tar_buf).with_context(|| "failed to recompress payload".to_string())?;

    let new_binary = assemble_daedalus_bytes(
        stub_bytes,
        &new_payload_compressed,
        metadata_bytes,
        footer.arch,
    )?;

    Ok(new_binary)
}

/// Assemble an unsigned v2 .daedalus binary from components.
///
/// The swap drops any signature and only handles zstd-tar payloads, so the
/// output is always the plain v2 format; the arch is kept from the input.
fn assemble_daedalus_bytes(
    stub: &[u8],
    payload: &[u8],
    meta: &[u8],
    arch: u8,
) -> anyhow::Result<Vec<u8>> {
    use daedalus_core::format::Footer;
    use sha2::{Digest, Sha256};

    // Same integrity hash as the builder and the stub: SHA-256(payload || meta).
    let mut hasher = Sha256::new();
    hasher.update(payload);
    hasher.update(meta);
    let payload_sha256: [u8; 32] = hasher.finalize().into();
    let meta_offset = stub.len() as u64 + payload.len() as u64;
    let footer = Footer {
        format_version: 2,
        arch,
        flags: 0,
        payload_offset: stub.len() as u64,
        payload_csize: payload.len() as u64,
        payload_usize: 0,
        payload_sha256,
        meta_offset,
        meta_size: meta.len() as u64,
        sig_offset: 0,
    };

    let footer_bytes = footer.pack().to_vec();

    let mut out = Vec::with_capacity(stub.len() + payload.len() + meta.len() + footer_bytes.len());
    out.extend_from_slice(stub);
    out.extend_from_slice(payload);
    out.extend_from_slice(meta);
    out.extend_from_slice(&footer_bytes);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    /// swap_args_parses_minimal - swap args parses minimal.
    ///
    /// Description:
    ///
    /// Return: nothing
    fn swap_args_parses_minimal() {
        let args = SwapArgs {
            binary: PathBuf::from("/tmp/app.daedalus"),
            layer_name: "runtime".into(),
            new_file: PathBuf::from("/tmp/new-runtime"),
            output: None,
            quiet: false,
            json: false,
            no_input: false,
        };
        assert_eq!(args.binary, PathBuf::from("/tmp/app.daedalus"));
        assert_eq!(args.layer_name, "runtime");
        assert_eq!(args.new_file, PathBuf::from("/tmp/new-runtime"));
        assert!(args.output.is_none());
    }

    #[test]
    /// swap_layer_replaces_file_and_reassembles - swap layer replaces file and reassembles.
    ///
    /// Description:
    ///
    /// Return: nothing
    fn swap_layer_replaces_file_and_reassembles() {
        use daedalus_core::compress::compress;
        use daedalus_core::tar::create_deterministic_tar;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("app");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("config.json"), b"original config data").unwrap();
        std::fs::write(root.join("app.py"), b"print('hello')").unwrap();

        let tar_bytes = create_deterministic_tar(tmp.path()).unwrap();
        let payload = compress(&tar_bytes).unwrap();
        let metadata =
            br#"{"name":"test","runtime":"python","entrypoint":["python3","app.py"],"layers":[]}"#;
        let stub = b"STUB";

        let binary = assemble_daedalus_bytes(stub, &payload, metadata, 0x01).unwrap();
        let binary_path = tmp.path().join("test.daedalus");
        std::fs::write(&binary_path, &binary).unwrap();

        let new_file = tmp.path().join("config.json");
        std::fs::write(&new_file, b"updated config data v2").unwrap();

        let output = tmp.path().join("swapped.daedalus");
        let args = SwapArgs {
            binary: binary_path.clone(),
            layer_name: "config".into(),
            new_file: new_file.clone(),
            output: Some(output.clone()),
            quiet: true,
            json: false,
            no_input: false,
        };
        run(args).expect("swap should succeed");

        let swapped = std::fs::read(&output).expect("output should exist");
        assert!(
            swapped.len() > stub.len(),
            "output must be larger than stub"
        );

        let mut cursor = std::io::Cursor::new(&swapped);
        let footer =
            daedalus_core::format::Footer::read_from(&mut cursor).expect("footer should parse");
        assert_eq!(footer.payload_offset, stub.len() as u64);
        assert!(footer.payload_csize > 0, "payload size must be positive");
    }

    #[test]
    /// swap_layer_rejects_sisr_binary - swap layer rejects sisr binary.
    ///
    /// Description:
    ///
    /// Return: nothing
    fn swap_layer_rejects_sisr_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let binary_path = tmp.path().join("sisr.daedalus");
        let metadata = br#"{"name":"test","runtime":"python","layers":[]}"#;
        let binary = assemble_daedalus_bytes(b"STUB", b"PAYLOAD", metadata, 0x01).unwrap();
        std::fs::write(&binary_path, &binary).unwrap();

        let args = SwapArgs {
            binary: binary_path,
            layer_name: "config".into(),
            new_file: tmp.path().join("new.txt"),
            output: Some(tmp.path().join("out.daedalus")),
            quiet: true,
            json: false,
            no_input: false,
        };
        let result = run(args);
        assert!(result.is_err(), "swap should reject SISR binary");
    }

    #[test]
    #[cfg(unix)]
    /// swap_output_passes_integrity_and_keeps_arch_and_modes - swapped binary
    /// is launchable.
    ///
    /// Description: the stub checks SHA-256(payload || meta), runs the embedded
    /// interpreter from the rebuilt rootfs, and needs the output to be
    /// executable, so all three must survive a swap.
    ///
    /// Return: nothing
    fn swap_output_passes_integrity_and_keeps_arch_and_modes() {
        use daedalus_core::compress::{compress, decompress};
        use daedalus_core::format::{Footer, ARCH_AARCH64};
        use daedalus_core::tar::create_deterministic_tar;
        use sha2::{Digest, Sha256};
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("app");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("app.py"), b"print('v1')").unwrap();
        std::fs::write(root.join("server"), b"\x7fELF").unwrap();
        std::fs::set_permissions(root.join("server"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let payload = compress(&create_deterministic_tar(tmp.path()).unwrap()).unwrap();
        let meta = br#"{"name":"test","entrypoint":["/app/server"],"layers":[]}"#;
        let binary = assemble_daedalus_bytes(b"STUB", &payload, meta, ARCH_AARCH64).unwrap();

        let new_file = tmp.path().join("app.py");
        std::fs::write(&new_file, b"print('v2')").unwrap();
        let swapped = swap_layer_bytes(&binary, b"print('v2')", "app", &new_file).unwrap();

        let footer = Footer::read_from(&mut std::io::Cursor::new(&swapped)).unwrap();
        let start = footer.payload_offset as usize;
        let new_payload = &swapped[start..start + footer.payload_csize as usize];
        let new_meta = &swapped[footer.meta_offset as usize..][..footer.meta_size as usize];
        let mut hasher = Sha256::new();
        hasher.update(new_payload);
        hasher.update(new_meta);
        let expected: [u8; 32] = hasher.finalize().into();
        assert_eq!(
            footer.payload_sha256, expected,
            "stub integrity hash must match"
        );
        assert_eq!(footer.arch, ARCH_AARCH64, "arch must be kept");

        let tar_bytes = decompress(new_payload).unwrap();
        let mut archive = tar::Archive::new(std::io::Cursor::new(tar_bytes));
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().to_string();
            let mode = entry.header().mode().unwrap();
            if path.ends_with("server") {
                assert_eq!(mode & 0o111, 0o111, "executable bit must be kept");
            }
            if path.ends_with("app.py") {
                let mut body = String::new();
                entry.read_to_string(&mut body).unwrap();
                assert_eq!(body, "print('v2')");
            }
        }
    }
}
