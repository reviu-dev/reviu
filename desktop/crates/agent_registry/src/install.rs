//! Download, verify and unpack the agents the registry ships as binaries.
//!
//! Each agent gets `<profile>/agents/<id>/`, holding one directory per
//! installed version. A version directory only appears once its archive is
//! verified and unpacked, so its presence alone means "ready to launch", and a
//! cached launch never touches the network.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use app_log::ResultExt as _;
use sha2::{Digest, Sha256};

use crate::model::{AgentId, AssetKind, BinaryTarget, RegistryAgent};

const VERSION_PREFIX: &str = "v_";
// A stale version is renamed before deletion so a half-deleted one never looks installed.
const RETIRED_PREFIX: &str = "retired_";
const STAGING_DIR: &str = ".staging";
const DOWNLOAD_FILE: &str = ".download";
const LOCK_FILE: &str = "install.lock";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
// Agent archives run to a few hundred megabytes; this only stops a stalled transfer.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(20 * 60);

/// One agent version to install for this machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryInstall {
  pub agent_id: AgentId,
  pub version: String,
  pub target: BinaryTarget,
}

impl BinaryInstall {
  pub fn for_agent(agent: &RegistryAgent) -> Option<Self> {
    Some(Self {
      agent_id: agent.id.clone(),
      version: agent.version.clone(),
      target: agent.binary_target()?.clone(),
    })
  }

  /// Already on disk: no lock, no network. `Ok(None)` means a download is due.
  pub fn find_installed(&self) -> Result<Option<InstalledAgent>> {
    let agent_dir = agent_install_dir(&self.agent_id)?;
    self.installed_in(&agent_dir)
  }

  /// Install unless another launch already did, then return the command.
  /// Blocking: call off the UI thread.
  pub fn install_blocking(&self) -> Result<InstalledAgent> {
    let agent_dir = agent_install_dir(&self.agent_id)?;
    self.install_in(&agent_dir, &HttpFetcher::new()?)
  }

  fn installed_in(&self, agent_dir: &Path) -> Result<Option<InstalledAgent>> {
    let directory = agent_dir.join(self.version_dir_name());
    if !directory.is_dir() {
      return Ok(None);
    }
    self.installed_at(directory).map(Some)
  }

  fn installed_at(&self, directory: PathBuf) -> Result<InstalledAgent> {
    let command = self.command_path()?;
    let program = directory.join(&command);
    if !program.is_file() {
      bail!(
        "`{}` is missing from {}. Remove that folder to reinstall.",
        self.target.cmd,
        directory.display()
      );
    }
    Ok(InstalledAgent {
      program,
      args: self.target.args.clone(),
      env: self.target.env.clone(),
      lease: InstallLease::acquire(directory),
    })
  }

  fn install_in(&self, agent_dir: &Path, fetcher: &dyn Fetcher) -> Result<InstalledAgent> {
    fs::create_dir_all(agent_dir).with_context(|| format!("creating {}", agent_dir.display()))?;
    // Two windows may start the same agent at once; the second one waits here
    // and then finds the first one's install.
    let lock = lock_file(agent_dir)?;
    lock
      .lock()
      .with_context(|| format!("locking {}", agent_dir.display()))?;
    if let Some(installed) = self.installed_in(agent_dir)? {
      return Ok(installed);
    }

    let staging = agent_dir.join(STAGING_DIR);
    let download = agent_dir.join(DOWNLOAD_FILE);
    let result = self.download_and_unpack(fetcher, &staging, &download);
    fs::remove_file(&download).ok();
    let directory = match result {
      Ok(()) => {
        let directory = agent_dir.join(self.version_dir_name());
        fs::rename(&staging, &directory)
          .with_context(|| format!("moving {} into {}", staging.display(), directory.display()))?;
        directory
      }
      Err(error) => {
        fs::remove_dir_all(&staging).ok();
        return Err(error);
      }
    };
    app_log::log(&format!(
      "installed {} {} into {}",
      self.agent_id,
      self.version,
      directory.display()
    ));
    self.installed_at(directory)
  }

  fn download_and_unpack(
    &self,
    fetcher: &dyn Fetcher,
    staging: &Path,
    download: &Path,
  ) -> Result<()> {
    let kind = self.target.asset_kind().ok_or_else(|| {
      anyhow!(
        "cannot install {}: unsupported download",
        self.target.archive
      )
    })?;
    let command = self.command_path()?;

    let digest = self
      .target
      .sha256
      .clone()
      .or_else(|| fetcher.release_digest(&self.target.archive));
    if digest.is_none() {
      log::warn!(
        "installing {} {} without a checksum: neither the registry nor the release publishes one",
        self.agent_id,
        self.version
      );
    }

    if staging.exists() {
      // Left over by an install that was killed half-way.
      fs::remove_dir_all(staging).with_context(|| format!("clearing {}", staging.display()))?;
    }
    fs::create_dir_all(staging).with_context(|| format!("creating {}", staging.display()))?;

    let mut file =
      File::create(download).with_context(|| format!("creating {}", download.display()))?;
    let mut hashing = HashingWriter::new(&mut file);
    fetcher
      .download(&self.target.archive, &mut hashing)
      .with_context(|| format!("downloading {}", self.target.archive))?;
    let actual = hashing.finish();
    file.flush()?;
    drop(file);
    if let Some(expected) = digest.as_deref()
      && !digest_matches(&actual, expected)
    {
      bail!(
        "checksum mismatch for {}: expected {expected}, got {actual}",
        self.target.archive
      );
    }

    unpack(kind, download, staging, &command)
      .with_context(|| format!("unpacking {}", self.target.archive))?;

    let program = staging.join(&command);
    if !program.is_file() {
      bail!(
        "the download for {} does not contain `{}`",
        self.agent_id,
        self.target.cmd
      );
    }
    make_executable(&program)?;
    Ok(())
  }

  fn command_path(&self) -> Result<PathBuf> {
    self
      .target
      .command_path()
      .ok_or_else(|| anyhow!("invalid agent command `{}`", self.target.cmd))
  }

  /// Keyed on the download itself, not just the version: a registry that
  /// republishes a version with a new archive gets a fresh install.
  fn version_dir_name(&self) -> String {
    let mut hasher = Sha256::new();
    hasher.update(self.version.as_bytes());
    hasher.update(b"\0");
    hasher.update(self.target.archive.as_bytes());
    if let Some(sha256) = &self.target.sha256 {
      hasher.update(b"\0");
      hasher.update(sha256.to_ascii_lowercase().as_bytes());
    }
    let hash = hex(&hasher.finalize());
    format!(
      "{VERSION_PREFIX}{}_{}",
      sanitize_path_component(&self.version),
      &hash[..16]
    )
  }
}

/// A launchable install. Holding it keeps its version from being cleaned up.
#[derive(Clone, Debug)]
pub struct InstalledAgent {
  pub program: PathBuf,
  pub args: Vec<String>,
  pub env: Vec<(String, String)>,
  pub lease: InstallLease,
}

impl InstalledAgent {
  pub fn directory(&self) -> &Path {
    &self.lease.directory
  }
}

/// Marks a version directory as in use by a running session of this process.
/// A second Reviu process does not see it, which is acceptable: on macOS and
/// Linux a running binary survives its deletion, and on Windows the deletion
/// fails and is retried on a later launch.
#[derive(Debug)]
pub struct InstallLease {
  directory: PathBuf,
}

impl InstallLease {
  fn acquire(directory: PathBuf) -> Self {
    *leases().entry(directory.clone()).or_default() += 1;
    Self { directory }
  }
}

impl Clone for InstallLease {
  fn clone(&self) -> Self {
    Self::acquire(self.directory.clone())
  }
}

impl Drop for InstallLease {
  fn drop(&mut self) {
    let mut leases = leases();
    if let Some(count) = leases.get_mut(&self.directory) {
      *count = count.saturating_sub(1);
      if *count == 0 {
        leases.remove(&self.directory);
      }
    }
  }
}

fn leases() -> std::sync::MutexGuard<'static, HashMap<PathBuf, usize>> {
  static LEASES: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();
  LEASES
    .get_or_init(Default::default)
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn is_leased(directory: &Path) -> bool {
  leases().contains_key(directory)
}

/// Delete the agent's other versions once `current` has started. Blocking.
pub fn remove_stale_installs(current: &InstalledAgent) -> Result<()> {
  let Some(agent_dir) = current.directory().parent() else {
    return Ok(());
  };
  remove_stale_installs_in(agent_dir, current.directory())
}

fn remove_stale_installs_in(agent_dir: &Path, current: &Path) -> Result<()> {
  let lock = lock_file(agent_dir)?;
  // An install in progress owns the directory; the next launch cleans up.
  if lock.try_lock().is_err() {
    return Ok(());
  }

  let mut retired = Vec::new();
  for entry in fs::read_dir(agent_dir)? {
    let entry = entry?;
    let path = entry.path();
    let name = entry.file_name().to_string_lossy().into_owned();
    if !entry.file_type()?.is_dir() || path == current {
      continue;
    }
    if name.starts_with(RETIRED_PREFIX) {
      retired.push(path);
    } else if name.starts_with(VERSION_PREFIX) && !is_leased(&path) {
      let target = agent_dir.join(format!("{RETIRED_PREFIX}{name}"));
      if fs::rename(&path, &target)
        .with_context(|| format!("retiring {}", path.display()))
        .log_err()
        .is_some()
      {
        retired.push(target);
      }
    }
  }
  drop(lock);

  for path in retired {
    fs::remove_dir_all(&path)
      .with_context(|| format!("removing {}", path.display()))
      .log_err();
  }
  Ok(())
}

fn lock_file(agent_dir: &Path) -> Result<File> {
  let path = agent_dir.join(LOCK_FILE);
  fs::OpenOptions::new()
    .create(true)
    .truncate(false)
    .write(true)
    .open(&path)
    .with_context(|| format!("opening {}", path.display()))
}

fn agent_install_dir(id: &AgentId) -> Result<PathBuf> {
  // Ids are validated at parse time, but this path is about to be written to.
  if !crate::is_safe_id(id.as_str()) {
    bail!("refusing to install agent with id {id:?}");
  }
  let profile = crate::profile_dir().ok_or_else(|| anyhow!("no config directory"))?;
  Ok(agents_dir_in(&profile).join(id.as_str()))
}

fn agents_dir_in(profile: &Path) -> PathBuf {
  profile.join("agents")
}

fn unpack(kind: AssetKind, download: &Path, destination: &Path, command: &Path) -> Result<()> {
  let file = File::open(download).with_context(|| format!("opening {}", download.display()))?;
  match kind {
    AssetKind::Zip => {
      zip::ZipArchive::new(file)?.extract(destination)?;
    }
    AssetKind::TarGz => unpack_tar(
      flate2::read::GzDecoder::new(io::BufReader::new(file)),
      destination,
    )?,
    AssetKind::TarBz2 => unpack_tar(
      bzip2::read::MultiBzDecoder::new(io::BufReader::new(file)),
      destination,
    )?,
    // A raw download is the command itself; naming it after `cmd` rather than
    // the URL copes with downloads served from a query string.
    AssetKind::Raw => {
      let program = destination.join(command);
      if let Some(parent) = program.parent() {
        fs::create_dir_all(parent)?;
      }
      fs::copy(download, &program).with_context(|| format!("writing {}", program.display()))?;
    }
  }
  Ok(())
}

fn unpack_tar(reader: impl Read, destination: &Path) -> Result<()> {
  let mut archive = tar::Archive::new(reader);
  // Some filesystems refuse to set mtimes, and nothing here needs them.
  archive.set_preserve_mtime(false);
  archive.unpack(destination)?;
  Ok(())
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<()> {
  use std::os::unix::fs::PermissionsExt as _;
  let mut permissions = fs::metadata(path)?.permissions();
  let mode = permissions.mode();
  if mode & 0o111 != 0o111 {
    permissions.set_mode(mode | 0o755);
    fs::set_permissions(path, permissions)
      .with_context(|| format!("marking {} executable", path.display()))?;
  }
  Ok(())
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<()> {
  Ok(())
}

trait Fetcher {
  fn download(&self, url: &str, writer: &mut dyn Write) -> Result<()>;
  /// The digest GitHub records for a release asset, when the URL is one.
  fn release_digest(&self, url: &str) -> Option<String>;
}

struct HttpFetcher {
  client: reqwest::blocking::Client,
}

impl HttpFetcher {
  fn new() -> Result<Self> {
    let client = reqwest::blocking::Client::builder()
      .user_agent(concat!("Reviu/", env!("CARGO_PKG_VERSION")))
      .connect_timeout(CONNECT_TIMEOUT)
      .timeout(DOWNLOAD_TIMEOUT)
      .build()?;
    Ok(Self { client })
  }
}

impl Fetcher for HttpFetcher {
  fn download(&self, url: &str, writer: &mut dyn Write) -> Result<()> {
    let mut response = self.client.get(url).send()?.error_for_status()?;
    io::copy(&mut response, writer)?;
    Ok(())
  }

  fn release_digest(&self, url: &str) -> Option<String> {
    let (owner, repo, tag) = github_release_parts(url)?;
    let api = format!("https://api.github.com/repos/{owner}/{repo}/releases/tags/{tag}");
    let release: GithubRelease = self
      .client
      .get(api)
      .header(reqwest::header::ACCEPT, "application/vnd.github+json")
      .send()
      .ok()?
      .error_for_status()
      .ok()?
      .json()
      .ok()?;
    release_asset_digest(&release, url)
  }
}

#[derive(serde::Deserialize)]
struct GithubRelease {
  #[serde(default)]
  assets: Vec<GithubAsset>,
}

#[derive(serde::Deserialize)]
struct GithubAsset {
  browser_download_url: String,
  #[serde(default)]
  digest: Option<String>,
}

/// `(owner, repo, tag)` for `https://github.com/<owner>/<repo>/releases/download/<tag>/<asset>`,
/// with the tag still percent-encoded, ready to go back into a URL.
fn github_release_parts(url: &str) -> Option<(String, String, String)> {
  let url = reqwest::Url::parse(url).ok()?;
  if url.scheme() != "https" || url.host_str()? != "github.com" {
    return None;
  }
  let segments: Vec<&str> = url.path_segments()?.collect();
  let [owner, repo, "releases", "download", tag, asset] = segments.as_slice() else {
    return None;
  };
  if asset.is_empty() {
    return None;
  }
  Some((owner.to_string(), repo.to_string(), tag.to_string()))
}

fn release_asset_digest(release: &GithubRelease, url: &str) -> Option<String> {
  let path = |url: &str| {
    reqwest::Url::parse(url)
      .ok()
      .map(|url| url.path().to_string())
  };
  let wanted = path(url)?;
  let digest = release
    .assets
    .iter()
    .find(|asset| path(&asset.browser_download_url).as_deref() == Some(wanted.as_str()))?
    .digest
    .as_deref()?;
  Some(digest.strip_prefix("sha256:")?.to_string())
}

struct HashingWriter<'a> {
  inner: &'a mut dyn Write,
  hasher: Sha256,
}

impl<'a> HashingWriter<'a> {
  fn new(inner: &'a mut dyn Write) -> Self {
    Self {
      inner,
      hasher: Sha256::new(),
    }
  }

  fn finish(self) -> String {
    hex(&self.hasher.finalize())
  }
}

impl Write for HashingWriter<'_> {
  fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
    let written = self.inner.write(buf)?;
    if let Some(chunk) = buf.get(..written) {
      self.hasher.update(chunk);
    }
    Ok(written)
  }

  fn flush(&mut self) -> io::Result<()> {
    self.inner.flush()
  }
}

fn digest_matches(actual: &str, expected: &str) -> bool {
  actual.eq_ignore_ascii_case(expected.trim())
}

fn hex(bytes: &[u8]) -> String {
  bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sanitize_path_component(input: &str) -> String {
  let sanitized: String = input
    .chars()
    .map(|character| match character {
      'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '_' | '-' => character,
      _ => '-',
    })
    .collect();
  if sanitized.is_empty() {
    "unknown".to_string()
  } else {
    sanitized
  }
}

#[cfg(test)]
mod tests {
  use std::cell::RefCell;

  use super::*;

  struct TempDir(PathBuf);

  impl TempDir {
    fn new(name: &str) -> Self {
      let path =
        std::env::temp_dir().join(format!("reviu-agent-install-{name}-{}", std::process::id()));
      fs::remove_dir_all(&path).ok();
      fs::create_dir_all(&path).expect("temp dir");
      Self(path)
    }
  }

  impl Drop for TempDir {
    fn drop(&mut self) {
      fs::remove_dir_all(&self.0).ok();
    }
  }

  #[derive(Default)]
  struct FakeFetcher {
    bodies: HashMap<String, Vec<u8>>,
    release_digests: HashMap<String, String>,
    downloads: RefCell<Vec<String>>,
  }

  impl FakeFetcher {
    fn serving(url: &str, body: Vec<u8>) -> Self {
      Self {
        bodies: HashMap::from([(url.to_string(), body)]),
        ..Default::default()
      }
    }
  }

  impl Fetcher for FakeFetcher {
    fn download(&self, url: &str, writer: &mut dyn Write) -> Result<()> {
      self.downloads.borrow_mut().push(url.to_string());
      let body = self
        .bodies
        .get(url)
        .ok_or_else(|| anyhow!("404 for {url}"))?;
      writer.write_all(body)?;
      Ok(())
    }

    fn release_digest(&self, url: &str) -> Option<String> {
      self.release_digests.get(url).cloned()
    }
  }

  fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
  }

  fn install(archive: &str, cmd: &str, sha256: Option<String>) -> BinaryInstall {
    BinaryInstall {
      agent_id: AgentId::new("test-agent"),
      version: "1.2.3".to_string(),
      target: BinaryTarget {
        triple: "darwin-aarch64".to_string(),
        archive: archive.to_string(),
        cmd: cmd.to_string(),
        args: vec!["acp".to_string()],
        env: vec![("AGENT_MODE".to_string(), "acp".to_string())],
        sha256,
      },
    }
  }

  fn tar_gz(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut builder = tar::Builder::new(encoder);
    for (path, contents, mode) in entries {
      let mut header = tar::Header::new_gnu();
      header.set_size(contents.len() as u64);
      header.set_mode(*mode);
      header.set_cksum();
      builder
        .append_data(&mut header, path, *contents)
        .expect("append tar entry");
    }
    builder
      .into_inner()
      .expect("finish tar")
      .finish()
      .expect("finish gzip")
  }

  fn zip(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
    for (path, contents, mode) in entries {
      let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(*mode);
      writer.start_file(*path, options).expect("start zip entry");
      writer.write_all(contents).expect("write zip entry");
    }
    writer.finish().expect("finish zip").into_inner()
  }

  #[cfg(unix)]
  fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o111 == 0o111)
  }

  #[cfg(not(unix))]
  fn is_executable(path: &Path) -> bool {
    path.is_file()
  }

  fn leftovers(agent_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(agent_dir)
      .expect("agent dir")
      .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
      .filter(|name| name != LOCK_FILE)
      .collect();
    names.sort();
    names
  }

  #[test]
  fn a_verified_tarball_installs_its_nested_command_and_is_reused_offline() {
    let temp = TempDir::new("tarball");
    let url = "https://example.com/agent-darwin-arm64.tar.gz";
    let body = tar_gz(&[
      ("bin/agent", b"#!/bin/sh\n", 0o755),
      ("README", b"hello", 0o644),
    ]);
    let spec = install(url, "./bin/agent", Some(sha256_hex(&body).to_uppercase()));
    let fetcher = FakeFetcher::serving(url, body);

    let installed = spec.install_in(&temp.0, &fetcher).expect("install");
    assert_eq!(installed.directory(), temp.0.join(spec.version_dir_name()));
    assert_eq!(installed.program, installed.directory().join("bin/agent"));
    assert!(is_executable(&installed.program));
    assert_eq!(installed.args, vec!["acp".to_string()]);
    assert_eq!(
      installed.env,
      vec![("AGENT_MODE".to_string(), "acp".to_string())]
    );
    assert_eq!(leftovers(&temp.0), vec![spec.version_dir_name()]);

    let found = spec
      .installed_in(&temp.0)
      .expect("lookup")
      .expect("installed");
    assert_eq!(found.program, installed.program);
    spec.install_in(&temp.0, &fetcher).expect("second install");
    assert_eq!(fetcher.downloads.borrow().len(), 1, "the cache is reused");
  }

  #[test]
  fn a_checksum_mismatch_installs_nothing() {
    let temp = TempDir::new("mismatch");
    let url = "https://example.com/agent.tar.gz";
    let spec = install(url, "./agent", Some("0".repeat(64)));
    let fetcher = FakeFetcher::serving(url, tar_gz(&[("agent", b"x", 0o755)]));

    let error = spec.install_in(&temp.0, &fetcher).expect_err("mismatch");
    assert!(
      format!("{error:#}").contains("checksum mismatch"),
      "{error:#}"
    );
    assert!(leftovers(&temp.0).is_empty(), "{:?}", leftovers(&temp.0));
    assert!(spec.installed_in(&temp.0).expect("lookup").is_none());
  }

  #[test]
  fn a_missing_digest_falls_back_to_the_github_release_one() {
    let temp = TempDir::new("release-digest");
    let url = "https://github.com/owner/repo/releases/download/v1/agent.tar.gz";
    let body = tar_gz(&[("agent", b"x", 0o755)]);
    let spec = install(url, "./agent", None);

    let mut fetcher = FakeFetcher::serving(url, body.clone());
    fetcher
      .release_digests
      .insert(url.to_string(), "f".repeat(64));
    let error = spec
      .install_in(&temp.0, &fetcher)
      .expect_err("wrong digest");
    assert!(
      format!("{error:#}").contains("checksum mismatch"),
      "{error:#}"
    );

    fetcher
      .release_digests
      .insert(url.to_string(), sha256_hex(&body));
    spec
      .install_in(&temp.0, &fetcher)
      .expect("verified install");

    let unverified = TempDir::new("no-digest");
    let spec = install("https://example.com/agent.tar.gz", "./agent", None);
    let fetcher = FakeFetcher::serving("https://example.com/agent.tar.gz", body);
    spec
      .install_in(&unverified.0, &fetcher)
      .expect("an agent without any digest still installs");
  }

  #[test]
  fn a_zip_keeps_the_executable_bit_of_a_nested_command() {
    let temp = TempDir::new("zip");
    let url = "https://example.com/agent.zip";
    let body = zip(&[
      ("dist-package/cursor-agent", b"bin", 0o755),
      ("dist-package/lib.js", b"js", 0o644),
    ]);
    let spec = install(url, "./dist-package/cursor-agent", Some(sha256_hex(&body)));
    let installed = spec
      .install_in(&temp.0, &FakeFetcher::serving(url, body))
      .expect("install");
    assert!(is_executable(&installed.program));
    assert!(installed.directory().join("dist-package/lib.js").is_file());
  }

  #[test]
  fn a_raw_download_is_saved_under_the_command_name() {
    let temp = TempDir::new("raw");
    let url = "https://example.com/download?channel=muse&file=muse-aarch64-macos";
    let spec = install(url, "./muse", None);
    let installed = spec
      .install_in(&temp.0, &FakeFetcher::serving(url, b"binary".to_vec()))
      .expect("install");
    assert_eq!(installed.program, installed.directory().join("muse"));
    assert!(is_executable(&installed.program));
  }

  #[test]
  fn an_archive_without_the_command_installs_nothing() {
    let temp = TempDir::new("no-command");
    let url = "https://example.com/agent.tar.gz";
    let spec = install(url, "./agent", None);
    let fetcher = FakeFetcher::serving(url, tar_gz(&[("other", b"x", 0o755)]));
    let error = spec.install_in(&temp.0, &fetcher).expect_err("no command");
    assert!(
      format!("{error:#}").contains("does not contain `./agent`"),
      "{error:#}"
    );
    assert!(leftovers(&temp.0).is_empty(), "{:?}", leftovers(&temp.0));
  }

  #[test]
  fn a_failed_download_leaves_no_partial_install() {
    let temp = TempDir::new("failed-download");
    let spec = install("https://example.com/agent.tar.gz", "./agent", None);
    spec
      .install_in(&temp.0, &FakeFetcher::default())
      .expect_err("404");
    assert!(leftovers(&temp.0).is_empty(), "{:?}", leftovers(&temp.0));
  }

  #[test]
  fn the_version_directory_follows_the_download_identity() {
    let name = |archive: &str, sha256: Option<&str>| {
      install(archive, "./agent", sha256.map(str::to_string)).version_dir_name()
    };
    let base = name("https://example.com/a.zip", None);
    assert!(base.starts_with("v_1.2.3_"), "{base}");
    assert_ne!(base, name("https://example.com/b.zip", None));
    let verified = name("https://example.com/a.zip", Some(&"a".repeat(64)));
    assert_ne!(base, verified);
    assert_eq!(
      verified,
      name("https://example.com/a.zip", Some(&"A".repeat(64)))
    );

    let mut odd = install("https://example.com/a.zip", "./agent", None);
    odd.version = "release/2.0 beta".to_string();
    assert!(odd.version_dir_name().starts_with("v_release-2.0-beta_"));
  }

  #[test]
  fn stale_versions_go_but_the_current_and_running_ones_stay() {
    let temp = TempDir::new("stale");
    let dir = |name: &str| {
      let path = temp.0.join(name);
      fs::create_dir_all(&path).expect("dir");
      path
    };
    let current = dir("v_2.0.0_current");
    let old = dir("v_1.0.0_old");
    let running = dir("v_1.5.0_running");
    let interrupted = dir("retired_v_0.9.0_interrupted");
    let unrelated = dir("notes");
    let lease = InstallLease::acquire(running.clone());

    remove_stale_installs_in(&temp.0, &current).expect("cleanup");
    assert!(current.is_dir());
    assert!(running.is_dir(), "a version still running is kept");
    assert!(unrelated.is_dir());
    assert!(!old.exists());
    assert!(!interrupted.exists());
    assert!(!temp.0.join("retired_v_1.0.0_old").exists());

    drop(lease);
    remove_stale_installs_in(&temp.0, &current).expect("second cleanup");
    assert!(!running.exists());
  }

  #[test]
  fn leases_count_every_holder() {
    let directory = PathBuf::from("/nonexistent/reviu-lease-test");
    let first = InstallLease::acquire(directory.clone());
    let second = first.clone();
    drop(first);
    assert!(is_leased(&directory));
    drop(second);
    assert!(!is_leased(&directory));
  }

  #[test]
  fn github_release_urls_split_into_owner_repo_and_tag() {
    assert_eq!(
      github_release_parts(
        "https://github.com/JetBrains/junie-acp-release/releases/download/4327.4/junie.zip"
      ),
      Some((
        "JetBrains".to_string(),
        "junie-acp-release".to_string(),
        "4327.4".to_string()
      ))
    );
    assert_eq!(
      github_release_parts("https://github.com/o/r/releases/download/release%2F2.3/a.zip")
        .map(|(_, _, tag)| tag),
      Some("release%2F2.3".to_string()),
      "the tag stays encoded for the API URL"
    );
    for url in [
      "https://downloads.cursor.com/lab/agent.tar.gz",
      "http://github.com/o/r/releases/download/v1/a.zip",
      "https://github.com/o/r/archive/v1.zip",
    ] {
      assert_eq!(github_release_parts(url), None, "{url}");
    }
  }

  #[test]
  fn the_release_digest_is_matched_on_the_asset_url() {
    let release: GithubRelease = serde_json::from_value(serde_json::json!({
      "assets": [
        {"browser_download_url": "https://github.com/o/r/releases/download/v1/other.zip", "digest": "sha256:aaa"},
        {"browser_download_url": "https://github.com/o/r/releases/download/v1/agent.zip", "digest": "sha256:bbb"},
        {"browser_download_url": "https://github.com/o/r/releases/download/v1/old.zip"}
      ]
    }))
    .expect("release json");
    let url = |asset: &str| format!("https://github.com/o/r/releases/download/v1/{asset}");
    assert_eq!(
      release_asset_digest(&release, &url("agent.zip")).as_deref(),
      Some("bbb")
    );
    assert_eq!(release_asset_digest(&release, &url("old.zip")), None);
    assert_eq!(release_asset_digest(&release, &url("missing.zip")), None);
  }

  #[test]
  fn installs_live_under_the_profile() {
    assert_eq!(
      agents_dir_in(Path::new("/tmp/cfg/reviu")).join("opencode"),
      PathBuf::from("/tmp/cfg/reviu/agents/opencode")
    );
  }
}
