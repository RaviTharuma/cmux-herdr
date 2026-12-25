//! Behavioral tests for the plugin-manager release-binary bootstrap.

use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const TARGET: &str = "x86_64-unknown-linux-gnu";
const PAYLOAD: &[u8] = b"verified cmux-herdr binary\n";

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn fixture_for(os: &str, arch: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(root.join("VERSION"), format!("{VERSION}\n")).unwrap();
    let source =
        fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/bin/cmux-herdr-fetch")).unwrap();
    let fetch = root.join("bin/cmux-herdr-fetch");
    write_executable(&fetch, &source);
    fs::copy(
        concat!(env!("CARGO_MANIFEST_DIR"), "/CHANGELOG.md"),
        root.join("CHANGELOG.md"),
    )
    .unwrap();
    let fake_bin = root.join("fake-bin");
    fs::create_dir(&fake_bin).unwrap();
    write_executable(
        &fake_bin.join("uname"),
        &format!(
            "#!/bin/sh\ncase \"${{1-}}\" in -s) echo '{os}';; -m) echo '{arch}';; *) echo '{os}';; esac\n"
        ),
    );
    (tmp, fetch, fake_bin)
}

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    fixture_for("Linux", "x86_64")
}

fn curl_script_for(hash: &str, target: &str) -> String {
    let asset = format!("cmux-herdr-{VERSION}-{target}");
    format!(
        r#"#!/bin/sh
out=
url=
secure=
secure_redirect=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --output) shift; out=$1 ;;
    --proto) shift; [ "$1" = '=https' ] && secure=1 ;;
    --proto-redir) shift; [ "$1" = '=https' ] && secure_redirect=1 ;;
    https://*) url=$1 ;;
  esac
  shift
done
[ "$secure" = 1 ] && [ "$secure_redirect" = 1 ] || exit 90
case "$url" in
  https://example.invalid/releases/v{VERSION}/SHA256SUMS)
    printf '%s  %s\n' '{hash}' '{asset}' > "$out" ;;
  https://example.invalid/releases/v{VERSION}/{asset})
    printf 'verified cmux-herdr binary\n' > "$out" ;;
  *) exit 91 ;;
esac
"#
    )
}

fn curl_script(hash: &str) -> String {
    curl_script_for(hash, TARGET)
}

fn run_fetch(fetch: &Path, fake_bin: &Path) -> std::process::Output {
    let system_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    Command::new("sh")
        .arg(fetch)
        .env("PATH", format!("{}:{system_path}", fake_bin.display()))
        .env_remove("CMUX_HERDR_ALLOW_SOURCE_BUILD")
        .env(
            "CMUX_HERDR_RELEASE_BASE_URL",
            "https://example.invalid/releases",
        )
        .output()
        .unwrap()
}

#[test]
fn installs_verified_asset_atomically_and_executable() {
    let (tmp, fetch, fake_bin) = fixture();
    let hash = sha256_hex(PAYLOAD);
    write_executable(&fake_bin.join("curl"), &curl_script(&hash));

    let output = run_fetch(&fetch, &fake_bin);
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let installed = tmp.path().join(".cmux-herdr/bin/cmux-herdr");
    assert_eq!(fs::read(&installed).unwrap(), PAYLOAD);
    assert_ne!(
        fs::metadata(installed).unwrap().permissions().mode() & 0o111,
        0
    );
}

#[test]
fn maps_all_release_platforms_to_expected_assets() {
    let cases = [
        ("Linux", "x86_64", "x86_64-unknown-linux-gnu"),
        ("Linux", "aarch64", "aarch64-unknown-linux-gnu"),
        ("Darwin", "x86_64", "x86_64-apple-darwin"),
        ("Darwin", "arm64", "aarch64-apple-darwin"),
    ];
    let hash = sha256_hex(PAYLOAD);
    for (os, arch, target) in cases {
        let (tmp, fetch, fake_bin) = fixture_for(os, arch);
        write_executable(&fake_bin.join("curl"), &curl_script_for(&hash, target));
        let output = run_fetch(&fetch, &fake_bin);
        assert!(
            output.status.success(),
            "{os}/{arch}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read(tmp.path().join(".cmux-herdr/bin/cmux-herdr")).unwrap(),
            PAYLOAD,
            "{os}/{arch}"
        );
    }
}

#[test]
fn checksum_mismatch_leaves_existing_install_untouched() {
    let (tmp, fetch, fake_bin) = fixture();
    let installed = tmp.path().join(".cmux-herdr/bin/cmux-herdr");
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    fs::write(&installed, b"existing-good-binary").unwrap();
    write_executable(&fake_bin.join("curl"), &curl_script(&"0".repeat(64)));

    let output = run_fetch(&fetch, &fake_bin);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("checksum mismatch"));
    assert_eq!(fs::read(installed).unwrap(), b"existing-good-binary");
}

#[test]
fn rejects_non_https_release_base_before_touching_install() {
    let (tmp, fetch, fake_bin) = fixture();
    let output = Command::new("sh")
        .arg(fetch)
        .env("PATH", format!("{}:/usr/bin:/bin", fake_bin.display()))
        .env(
            "CMUX_HERDR_RELEASE_BASE_URL",
            "http://example.invalid/releases",
        )
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("must use https://"));
    assert!(!tmp.path().join(".cmux-herdr/bin/cmux-herdr").exists());
}

#[test]
fn unsupported_platform_uses_source_build_only_with_opt_in() {
    let (tmp, fetch, fake_bin) = fixture();
    write_executable(
        &fake_bin.join("uname"),
        "#!/bin/sh\ncase \"${1-}\" in -s) echo Plan9;; -m) echo mips;; esac\n",
    );
    write_executable(
        &fake_bin.join("cargo"),
        "#!/bin/sh\nmkdir -p \"$CARGO_TARGET_DIR/release\"\nprintf 'source-built binary\\n' > \"$CARGO_TARGET_DIR/release/cmux-herdr\"\n",
    );

    let output = Command::new("sh")
        .arg(&fetch)
        .env("PATH", format!("{}:/usr/bin:/bin", fake_bin.display()))
        .env("CMUX_HERDR_ALLOW_SOURCE_BUILD", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read(tmp.path().join(".cmux-herdr/bin/cmux-herdr")).unwrap(),
        b"source-built binary\n"
    );
}

#[test]
fn unsupported_platform_without_cargo_keeps_existing_install() {
    let (tmp, fetch, fake_bin) = fixture();
    write_executable(
        &fake_bin.join("uname"),
        "#!/bin/sh\ncase \"${1-}\" in -s) echo Plan9;; -m) echo mips;; esac\n",
    );
    let installed = tmp.path().join(".cmux-herdr/bin/cmux-herdr");
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    fs::write(&installed, b"existing-good-binary").unwrap();

    let output = Command::new("sh")
        .arg(fetch)
        .env("PATH", format!("{}:/usr/bin:/bin", fake_bin.display()))
        .env(
            "CMUX_HERDR_RELEASE_BASE_URL",
            "https://example.invalid/releases",
        )
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unsupported platform"));
    assert_eq!(fs::read(installed).unwrap(), b"existing-good-binary");
}

#[test]
fn refuses_symlinked_install_directory() {
    let (tmp, fetch, fake_bin) = fixture();
    let redirected = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(redirected.path(), tmp.path().join(".cmux-herdr")).unwrap();
    let hash = sha256_hex(PAYLOAD);
    write_executable(&fake_bin.join("curl"), &curl_script(&hash));

    let output = run_fetch(&fetch, &fake_bin);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("refusing symlinked install directory")
    );
    assert!(fs::read_dir(redirected.path()).unwrap().next().is_none());
}

#[test]
fn network_failure_never_invokes_cargo_or_replaces_existing_binary() {
    let (tmp, fetch, fake_bin) = fixture();
    let installed = tmp.path().join(".cmux-herdr/bin/cmux-herdr");
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    fs::write(&installed, b"existing-good-binary").unwrap();
    write_executable(&fake_bin.join("curl"), "#!/bin/sh\nexit 7\n");
    write_executable(
        &fake_bin.join("cargo"),
        &format!(
            "#!/bin/sh\ntouch '{}/cargo-called'\nexit 1\n",
            tmp.path().display()
        ),
    );
    let output = run_fetch(&fetch, &fake_bin);
    assert!(!output.status.success());
    assert!(!tmp.path().join("cargo-called").exists());
    assert_eq!(fs::read(installed).unwrap(), b"existing-good-binary");
    assert!(String::from_utf8_lossy(&output.stderr).contains("CMUX_HERDR_ALLOW_SOURCE_BUILD=1"));
}

fn curl_script_untagged_preferred(fallback_hash: &str) -> String {
    // The preferred tag answers 404 for every file; the older tag answers
    // SHA256SUMS and the asset. The old asset payload is the verified one.
    let old_asset = "cmux-herdr-0.8.0-x86_64-unknown-linux-gnu";
    format!(
        r#"#!/bin/sh
out=
url=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --output) shift; out=$1 ;;
    https://*) url=$1 ;;
  esac
  shift
done
case "$url" in
  https://example.invalid/releases/v{VERSION}/*) exit 22 ;;
  https://example.invalid/releases/v0.8.0/SHA256SUMS)
    printf '%s  %s\n' '{fallback_hash}' '{old_asset}' > "$out" ;;
  https://example.invalid/releases/v0.8.0/{old_asset})
    printf 'verified cmux-herdr binary\n' > "$out" ;;
  *) exit 91 ;;
esac
"#
    )
}

#[test]
fn untagged_preferred_release_falls_back_to_a_published_older_release() {
    // Between the version merge and the maintainer's tag the plugin manager
    // must keep installing: the fetch script walks older tags until one has
    // published assets instead of hard-failing every fresh install.
    let (tmp, fetch, fake_bin) = fixture();
    let hash = sha256_hex(PAYLOAD);
    write_executable(
        &fake_bin.join("curl"),
        &curl_script_untagged_preferred(&hash),
    );

    let output = run_fetch(&fetch, &fake_bin);
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let installed = tmp.path().join(".cmux-herdr/bin/cmux-herdr");
    assert_eq!(fs::read(&installed).unwrap(), PAYLOAD);
}

#[test]
fn untagged_fallback_never_installs_an_unverified_asset() {
    // The fallback path verifies the checksum of the older asset exactly like
    // the preferred path: a mismatch leaves any existing install untouched.
    let (tmp, fetch, fake_bin) = fixture();
    let installed = tmp.path().join(".cmux-herdr/bin/cmux-herdr");
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    fs::write(&installed, b"existing-good-binary").unwrap();
    write_executable(
        &fake_bin.join("curl"),
        &curl_script_untagged_preferred(&"1".repeat(64)),
    );

    let output = run_fetch(&fetch, &fake_bin);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("checksum mismatch"),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(installed).unwrap(), b"existing-good-binary");
}

#[test]
fn bootstraps_real_binary_and_executes_help_and_version_offline() {
    let (tmp, fetch, fake_bin) = fixture();
    let binary = std::env::var("CMUX_HERDR_SMOKE_BINARY")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_cmux-herdr").to_string());
    let payload = fs::read(&binary).unwrap();
    let hash = sha256_hex(&payload);
    fs::write(tmp.path().join("payload"), payload).unwrap();
    fs::write(
        tmp.path().join("SHA256SUMS"),
        format!("{hash}  cmux-herdr-{VERSION}-{TARGET}\n"),
    )
    .unwrap();
    write_executable(&fake_bin.join("curl"), &format!(
        "#!/bin/sh\nwhile [ \"$#\" -gt 0 ]; do case \"$1\" in --output) shift; out=$1;; https://*) url=$1;; esac; shift; done\ncase \"$url\" in */SHA256SUMS) cp '{0}/SHA256SUMS' \"$out\";; *) cp '{0}/payload' \"$out\";; esac\n", tmp.path().display()));
    let output = run_fetch(&fetch, &fake_bin);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let provenance = String::from_utf8_lossy(&output.stdout);
    assert!(provenance.contains(&hash));
    assert!(provenance.contains("https://example.invalid/releases/"));
    let launcher = tmp.path().join("bin/cmux-herdr");
    fs::copy(
        concat!(env!("CARGO_MANIFEST_DIR"), "/bin/cmux-herdr"),
        &launcher,
    )
    .unwrap();
    let output = Command::new(&launcher).arg("--version").output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("cmux-herdr {VERSION}")
    );
    let output = Command::new(&launcher).arg("--help").output().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("watch"));
}
