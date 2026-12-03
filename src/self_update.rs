use anyhow::{anyhow, bail, Context, Result};
use colored::Colorize;
use semver::Version;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

const REPO_URL: &str = env!("CARGO_PKG_REPOSITORY");
const BIN_NAME: &str = if cfg!(windows) {
    "claude-code-sync.exe"
} else {
    "claude-code-sync"
};

const MAX_DOWNLOAD_BYTES: u64 = 200 * 1024 * 1024;
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const SKIP_UPDATE_ENV: &str = "CLAUDE_CODE_SYNC_NO_UPDATE";

fn release_asset() -> Option<&'static str> {
    let asset = match (
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg!(target_env = "musl"),
    ) {
        ("linux", "x86_64", false) => "claude-code-sync-linux-x86_64.tar.gz",
        ("linux", "x86_64", true) => "claude-code-sync-linux-x86_64-musl.tar.gz",
        ("linux", "aarch64", false) => "claude-code-sync-linux-aarch64.tar.gz",
        ("linux", "aarch64", true) => "claude-code-sync-linux-aarch64-musl.tar.gz",
        ("macos", "x86_64", _) => "claude-code-sync-macos-x86_64.tar.gz",
        ("macos", "aarch64", _) => "claude-code-sync-macos-aarch64.tar.gz",
        ("windows", "x86_64", _) => "claude-code-sync-windows-x86_64.exe.zip",
        ("windows", "aarch64", _) => "claude-code-sync-windows-aarch64.exe.zip",
        _ => return None,
    };
    Some(asset)
}

fn is_installed_by_cargo(exe: &Path) -> bool {
    let path = exe.to_string_lossy().replace('\\', "/").to_lowercase();
    path.contains("/.cargo/bin/")
}

fn get_cargo_install_command() -> String {
    format!("cargo install --locked --git {REPO_URL}")
}

fn normalize_tag(version: &str) -> String {
    let version = version.trim();
    if version.starts_with('v') {
        version.to_string()
    } else {
        format!("v{version}")
    }
}

fn parse_tag(tag: &str) -> Result<Version> {
    Version::parse(tag.trim_start_matches('v'))
        .with_context(|| format!("'{tag}' is not a valid release version"))
}

fn tag_from_location(location: &str) -> Option<&str> {
    let (_, tag) = location.rsplit_once("/releases/tag/")?;
    let tag = tag.trim_end_matches('/');
    (!tag.is_empty() && !tag.contains('/')).then_some(tag)
}

fn parse_checksum(contents: &str) -> Option<String> {
    let hash = contents.split_whitespace().next()?.to_ascii_lowercase();
    (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hash)
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn agent(follow_redirects: bool, timeout: Duration) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .user_agent(concat!("claude-code-sync/", env!("CARGO_PKG_VERSION")))
        .timeout_global(Some(timeout))
        .max_redirects(if follow_redirects { 10 } else { 0 });
    #[cfg(windows)]
    let config = config.tls_config(
        ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::NativeTls)
            .build(),
    );
    config.build().new_agent()
}

fn latest_tag() -> Result<String> {
    let url = format!("{REPO_URL}/releases/latest");
    let response = agent(false, CHECK_TIMEOUT)
        .get(&url)
        .call()
        .with_context(|| format!("failed to query {url}"))?;
    let location = response
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            anyhow!(
                "{url} did not redirect to a release (HTTP {})",
                response.status()
            )
        })?;
    tag_from_location(location)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("unexpected redirect target for latest release: {location}"))
}

fn download(url: &str) -> Result<Vec<u8>> {
    agent(true, DOWNLOAD_TIMEOUT)
        .get(url)
        .call()
        .with_context(|| format!("failed to download {url}"))?
        .body_mut()
        .with_config()
        .limit(MAX_DOWNLOAD_BYTES)
        .read_to_vec()
        .with_context(|| format!("failed to read {url}"))
}

#[cfg(not(windows))]
fn extract_binary(archive: &[u8]) -> Result<Vec<u8>> {
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in tar
        .entries()
        .context("release archive is not a valid .tar.gz")?
    {
        let mut entry = entry?;
        if entry.path()?.file_name() == Some(std::ffi::OsStr::new(BIN_NAME)) {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            return Ok(bytes);
        }
    }
    bail!("release archive does not contain {BIN_NAME}")
}

#[cfg(windows)]
fn extract_binary(archive: &[u8]) -> Result<Vec<u8>> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive))
        .context("release archive is not a valid .zip")?;
    let mut entry = zip
        .by_name(BIN_NAME)
        .with_context(|| format!("release archive does not contain {BIN_NAME}"))?;
    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn install_binary(binary: &[u8]) -> Result<()> {
    let mut staged = tempfile::NamedTempFile::new().context("failed to create a temp file")?;
    std::io::Write::write_all(&mut staged, binary)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(staged.path(), std::fs::Permissions::from_mode(0o755))?;
    }
    self_replace::self_replace(staged.path()).context(
        "failed to replace the running binary (is its directory writable? a system \
         path may need sudo)",
    )
}

fn install_release(tag: &str, asset: &str) -> Result<()> {
    let url = format!("{REPO_URL}/releases/download/{tag}/{asset}");
    println!("{} {} ({})...", "Downloading".cyan(), asset, tag);
    let archive = download(&url)?;
    let checksum_file = String::from_utf8(download(&format!("{url}.sha256"))?)
        .context("checksum file is not valid UTF-8")?;
    let expected = parse_checksum(&checksum_file)
        .ok_or_else(|| anyhow!("malformed checksum file for {asset}"))?;
    let actual = sha256_hex(&archive);
    if expected != actual {
        bail!("checksum mismatch for {asset}: expected {expected}, got {actual}");
    }

    let binary = extract_binary(&archive)?;
    install_binary(&binary)
}

fn running_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("cannot locate the running executable")?;
    Ok(exe.canonicalize().unwrap_or(exe))
}

pub fn update_before_sync() -> Result<()> {
    let update_is_skipped = std::env::var_os(SKIP_UPDATE_ENV).is_some();
    if update_is_skipped {
        return Ok(());
    }
    let current = parse_tag(env!("CARGO_PKG_VERSION"))?;
    let tag = latest_tag()?;
    let wanted = parse_tag(&tag)?;
    if wanted <= current {
        return Ok(());
    }

    let exe = running_exe()?;
    let installed_by_cargo = is_installed_by_cargo(&exe);
    if installed_by_cargo {
        println!(
            "{} {} → {} (run {})",
            "Update available:".yellow().bold(),
            current,
            wanted.to_string().green(),
            get_cargo_install_command().cyan()
        );
        return Ok(());
    }
    let Some(asset) = release_asset() else {
        return Ok(());
    };

    install_release(&tag, asset)?;
    println!(
        "{} claude-code-sync {} → {}, restarting",
        "Updated".green().bold(),
        current,
        wanted
    );
    restart(&exe)
}

fn restart(exe: &Path) -> Result<()> {
    let mut command = std::process::Command::new(exe);
    command
        .args(std::env::args_os().skip(1))
        .env(SKIP_UPDATE_ENV, "1");

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = command.exec();
        Err(error).with_context(|| format!("failed to restart {}", exe.display()))
    }

    #[cfg(not(unix))]
    {
        crate::run_lock::release_before_restart();
        let status = command
            .status()
            .with_context(|| format!("failed to restart {}", exe.display()))?;
        std::process::exit(status.code().unwrap_or(1));
    }
}

pub fn self_update(
    check_only: bool,
    target: Option<&str>,
    force: bool,
    assume_yes: bool,
) -> Result<()> {
    let current = parse_tag(env!("CARGO_PKG_VERSION"))?;
    let tag = match target {
        Some(v) => normalize_tag(v),
        None => latest_tag()?,
    };
    let wanted = parse_tag(&tag)?;

    let up_to_date = if target.is_some() {
        wanted == current
    } else {
        wanted <= current
    };

    if check_only {
        if up_to_date {
            println!("{} claude-code-sync {} is up to date", "✓".green(), current);
        } else {
            println!(
                "{} {} → {} (run {})",
                "Update available:".yellow().bold(),
                current,
                wanted.to_string().green(),
                "claude-code-sync self-update".cyan()
            );
        }
        return Ok(());
    }

    if up_to_date && !force {
        println!(
            "{} claude-code-sync {} is already installed",
            "✓".green(),
            current
        );
        return Ok(());
    }

    let exe = running_exe()?;
    let installed_by_cargo = is_installed_by_cargo(&exe);
    if installed_by_cargo && !force {
        bail!(
            "{} is managed by cargo; update it with:\n  {}\n(pass --force to replace it anyway)",
            exe.display(),
            get_cargo_install_command()
        );
    }

    let asset = release_asset().ok_or_else(|| {
        anyhow!(
            "no prebuilt release for {}-{}; update with: {}",
            std::env::consts::OS,
            std::env::consts::ARCH,
            get_cargo_install_command()
        )
    })?;

    let question = format!("Replace claude-code-sync {current} with {wanted}?");
    let rerun_hint = format!(
        "Re-run with {} to install {current} → {wanted}",
        "--yes".bold()
    );
    let approved =
        crate::interactive_conflict::ask_confirmation(&question, &rerun_hint, assume_yes);
    if !approved {
        println!("  {}", "Nothing was changed.".yellow());
        return Ok(());
    }

    install_release(&tag, asset)?;

    println!(
        "{} claude-code-sync {} → {} ({})",
        "Updated".green().bold(),
        current,
        wanted,
        exe.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_tag_adds_missing_v() {
        assert_eq!(normalize_tag("0.3.3"), "v0.3.3");
        assert_eq!(normalize_tag("v0.3.3"), "v0.3.3");
        assert_eq!(normalize_tag(" 1.0.0 "), "v1.0.0");
    }

    #[test]
    fn parse_tag_accepts_both_forms() {
        assert_eq!(parse_tag("v0.3.3").unwrap(), Version::new(0, 3, 3));
        assert_eq!(parse_tag("0.3.3").unwrap(), Version::new(0, 3, 3));
        assert!(parse_tag("latest").is_err());
    }

    #[test]
    fn tag_from_location_reads_release_redirect() {
        assert_eq!(
            tag_from_location("https://github.com/o/r/releases/tag/v0.3.3"),
            Some("v0.3.3")
        );
        assert_eq!(
            tag_from_location("https://github.com/o/r/releases/tag/v1.2.0/"),
            Some("v1.2.0")
        );
        assert_eq!(tag_from_location("https://github.com/o/r/releases"), None);
        assert_eq!(
            tag_from_location("https://github.com/o/r/releases/tag/"),
            None
        );
    }

    #[test]
    fn parse_checksum_reads_sha256sum_format() {
        let hash = "ac67e4bafff4ccffdd3e80fa148f1afa29e2b4ec2c4d5bbb52a16d1f81f32ff5";
        assert_eq!(
            parse_checksum(&format!("{hash}  claude-code-sync-linux-x86_64.tar.gz\n")),
            Some(hash.to_string())
        );
        assert_eq!(parse_checksum(&hash.to_uppercase()), Some(hash.to_string()));
        assert_eq!(parse_checksum("not-a-hash  file"), None);
        assert_eq!(parse_checksum(""), None);
    }

    #[test]
    fn sha256_hex_matches_known_digest() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn cargo_install_detected_from_install_path() {
        let detect = |p: &str| is_installed_by_cargo(Path::new(p));
        assert!(detect("/home/me/.cargo/bin/claude-code-sync"));
        assert!(detect(r"C:\Users\me\.cargo\bin\claude-code-sync.exe"));
        assert!(!detect("/home/me/.local/bin/claude-code-sync"));
        assert!(!detect("/usr/local/bin/claude-code-sync"));
        assert!(!detect(
            "/nix/store/abc-claude-code-sync-0.3.3/bin/claude-code-sync"
        ));
        assert!(!detect(
            "/opt/homebrew/Cellar/claude-code-sync/0.3.3/bin/claude-code-sync"
        ));
    }

    #[test]
    fn this_platform_has_a_release_asset() {
        assert!(release_asset().is_some());
    }

    #[cfg(not(windows))]
    #[test]
    fn extract_binary_finds_the_executable() {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        ));
        for (name, body) in [("README.md", &b"docs"[..]), (BIN_NAME, &b"\x7fELF"[..])] {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append_data(&mut header, name, body).unwrap();
        }
        let archive = builder.into_inner().unwrap().finish().unwrap();

        assert_eq!(extract_binary(&archive).unwrap(), b"\x7fELF");
        assert!(extract_binary(b"not an archive").is_err());
    }
}
