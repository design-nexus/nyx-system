//! GnuPG sealing, signature verification, and primary fingerprint checks.

use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
};
use tempfile::NamedTempFile;

const MAX_BUNDLE: u64 = 262_144;
const MAX_CIPHERTEXT: u64 = 2 * 1024 * 1024;
const MAX_SYNC_PLAINTEXT: usize = 262_144;
pub const MAX_SYNC_PACKET: usize = 2 * 1024 * 1024;

fn gpg_bin() -> String {
    std::env::var("NYX_GPG_BIN").unwrap_or_else(|_| "gpg".into())
}

fn timeout_bin() -> String {
    std::env::var("NYX_TIMEOUT_BIN").unwrap_or_else(|_| "timeout".into())
}

fn timed() -> Command {
    let mut command = Command::new(timeout_bin());
    command.args([
        "--kill-after=2s",
        "20s",
        &gpg_bin(),
        "--no-options",
        "--batch",
        "--no-tty",
    ]);
    command
}

pub fn encrypt(recipient: &str, destination: &Path, document: &[u8]) -> Result<()> {
    ensure!(
        document.len() as u64 <= MAX_BUNDLE,
        "Configuration bundle is too large"
    );
    ensure!(
        !recipient.is_empty() && !recipient.starts_with('-'),
        "A valid GnuPG recipient is required"
    );
    let directory = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file = NamedTempFile::new_in(directory)?;
    let mut gpg = timed()
        .args([
            "--no-encrypt-to",
            "--recipient",
            recipient,
            "--encrypt",
            "--",
        ])
        .stdin(Stdio::piped())
        .stdout(file.reopen()?)
        .spawn()
        .context("Could not start GnuPG")?;
    let write = gpg.stdin.take().unwrap().write_all(document);
    ensure!(
        gpg.wait()?.success(),
        "GnuPG could not encrypt the configuration bundle"
    );
    write?;
    file.as_file().sync_all()?;
    file.persist_noclobber(destination)
        .context("Could not save the encrypted bundle")?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

pub fn decrypt(source: &Path) -> Result<String> {
    let file = File::open(source)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_CIPHERTEXT,
        "Invalid encrypted bundle size"
    );
    let mut gpg = timed()
        .args([
            "--max-output",
            "262144",
            "--decrypt",
            "--",
        ])
        .stdin(file)
        .stdout(Stdio::piped())
        .spawn()
        .context("Could not start GnuPG")?;
    let mut decoded = Vec::new();
    let read = gpg
        .stdout
        .take()
        .unwrap()
        .take(MAX_BUNDLE + 1)
        .read_to_end(&mut decoded);
    if read.is_err() || decoded.len() as u64 > MAX_BUNDLE {
        let _ = gpg.kill();
    }
    ensure!(
        gpg.wait()?.success(),
        "GnuPG could not decrypt the configuration bundle"
    );
    read?;
    ensure!(
        decoded.len() as u64 <= MAX_BUNDLE,
        "Configuration bundle is too large"
    );
    Ok(String::from_utf8(decoded)?)
}

pub fn fingerprint(input: &str) -> Option<String> {
    (matches!(input.len(), 40 | 64) && input.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| input.to_ascii_uppercase())
}

pub fn check_key(key: &str, secret: bool) -> Result<()> {
    let output = timed()
        .args([
            "--with-colons",
            "--fingerprint",
            if secret {
                "--list-secret-keys"
            } else {
                "--list-keys"
            },
            "--",
            key,
        ])
        .output()
        .context("Could not start GnuPG")?;
    ensure!(
        output.status.success(),
        "The device key is unavailable in GnuPG"
    );
    let lines = std::str::from_utf8(&output.stdout)?;
    let mut primary = false;
    for line in lines.lines() {
        let mut fields = line.split(':');
        match fields.next() {
            Some("pub" | "sec") => primary = true,
            Some("sub" | "ssb") => primary = false,
            Some("fpr") if primary && fields.nth(8) == Some(key) => return Ok(()),
            _ => {}
        }
    }
    anyhow::bail!("Use the primary GnuPG fingerprint of the device")
}

fn sync_filter(args: &[&str], input: &[u8]) -> Result<std::process::Output> {
    let mut child = timed()
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Could not start GnuPG")?;
    let mut stdin = child.stdin.take().unwrap();
    std::thread::scope(|scope| -> Result<_> {
        let write = scope.spawn(move || stdin.write_all(input));
        let output = child.wait_with_output()?;
        ensure!(
            output.status.success(),
            "GnuPG could not process the Settings Sync packet"
        );
        write.join().expect("GnuPG input thread did not panic")?;
        Ok(output)
    })
}

pub fn seal(sender: &str, recipient: &str, plaintext: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        plaintext.len() <= MAX_SYNC_PLAINTEXT,
        "Settings Sync packet exceeds the plaintext limit"
    );
    let output = sync_filter(
        &[
            "--no-encrypt-to",
            "--trust-model",
            "always",
            "--local-user",
            sender,
            "--recipient",
            recipient,
            "--output",
            "-",
            "--sign",
            "--encrypt",
        ],
        plaintext,
    )?;
    ensure!(
        output.stdout.len() <= MAX_SYNC_PACKET,
        "Encrypted Settings Sync packet is too large"
    );
    Ok(output.stdout)
}

pub fn open(packet: &[u8]) -> Result<(String, Vec<u8>)> {
    ensure!(
        !packet.is_empty() && packet.len() <= MAX_SYNC_PACKET,
        "Invalid encrypted Settings Sync packet size"
    );
    let output = sync_filter(
        &["--status-fd", "2", "--max-output", "262144", "--decrypt"],
        packet,
    )?;
    let status = String::from_utf8_lossy(&output.stderr);
    let mut decrypted = false;
    let mut signer = None;
    for line in status
        .lines()
        .filter_map(|line| line.strip_prefix("[GNUPG:] "))
    {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        match fields.first().copied() {
            Some("DECRYPTION_OKAY") => decrypted = true,
            Some("VALIDSIG") => {
                ensure!(signer.is_none(), "Settings Sync packets require one signer");
                let key = fields
                    .get(10)
                    .or_else(|| fields.get(1))
                    .and_then(|value| fingerprint(value));
                signer = Some(key.context("Missing GnuPG signer fingerprint")?);
            }
            Some("BADSIG" | "ERRSIG" | "EXPSIG" | "EXPKEYSIG" | "REVKEYSIG" | "KEYREVOKED") => {
                anyhow::bail!("The Settings Sync signature is invalid, expired, or revoked");
            }
            _ => {}
        }
    }
    ensure!(decrypted, "Settings Sync packets must be encrypted");
    Ok((
        signer.context("Settings Sync packets must be signed")?,
        output.stdout,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_accepts_v4_and_v5_hex_only() {
        assert_eq!(
            fingerprint("0123456789abcdef0123456789abcdef01234567"),
            Some("0123456789ABCDEF0123456789ABCDEF01234567".into())
        );
        assert!(fingerprint("short").is_none());
        assert!(fingerprint("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").is_none());
    }
}
