use serde::{Deserialize, Serialize};

/// Identifies an agent in the ACP registry (`claude-acp`, `pi-acp`, ...).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct AgentId(pub String);

impl AgentId {
  pub fn new(id: impl Into<String>) -> Self {
    Self(id.into())
  }

  pub fn as_str(&self) -> &str {
    &self.0
  }
}

impl std::fmt::Display for AgentId {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(&self.0)
  }
}

impl From<&str> for AgentId {
  fn from(value: &str) -> Self {
    Self(value.to_string())
  }
}

/// How an agent is launched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Distribution {
  /// Run through a package runner: `npx -y <package> <args>` or `uvx <package>`.
  Command {
    runner: Runner,
    package: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
  },
  /// Per-target archives to download, verify and extract (see `install`).
  Binary { targets: Vec<BinaryTarget> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Runner {
  Npx,
  Uvx,
}

impl Runner {
  pub fn program(self) -> &'static str {
    match self {
      Runner::Npx => "npx",
      Runner::Uvx => "uvx",
    }
  }

  /// Args that precede the package name.
  pub fn runner_args(self) -> &'static [&'static str] {
    match self {
      // Answer the install prompt so a first run is not stuck on stdin.
      Runner::Npx => &["-y"],
      Runner::Uvx => &[],
    }
  }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryTarget {
  pub triple: String,
  pub archive: String,
  pub cmd: String,
  pub args: Vec<String>,
  pub env: Vec<(String, String)>,
  /// Not every entry publishes a digest: the installer then looks for the one
  /// GitHub keeps for release assets, and installs unverified without it.
  pub sha256: Option<String>,
}

/// What a target's download is, judged from its URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssetKind {
  Zip,
  TarGz,
  TarBz2,
  /// The executable itself.
  Raw,
}

impl BinaryTarget {
  /// `None` for installers and archive formats we cannot unpack: saving one
  /// as a raw binary would leave a broken install.
  pub fn asset_kind(&self) -> Option<AssetKind> {
    const UNSUPPORTED_SUFFIXES: &[&str] = &[
      ".dmg",
      ".pkg",
      ".deb",
      ".rpm",
      ".msi",
      ".appimage",
      ".tar.xz",
      ".txz",
      ".tar",
      ".gz",
      ".bz2",
      ".xz",
      ".7z",
    ];
    let url = reqwest::Url::parse(&self.archive).ok()?;
    if url.scheme() != "https" {
      return None;
    }
    let path = url.path().to_ascii_lowercase();
    if path.ends_with(".zip") {
      Some(AssetKind::Zip)
    } else if path.ends_with(".tar.gz") || path.ends_with(".tgz") {
      Some(AssetKind::TarGz)
    } else if path.ends_with(".tar.bz2") || path.ends_with(".tbz2") {
      Some(AssetKind::TarBz2)
    } else if UNSUPPORTED_SUFFIXES
      .iter()
      .any(|suffix| path.ends_with(suffix))
    {
      None
    } else {
      Some(AssetKind::Raw)
    }
  }

  /// `cmd` inside the install directory. The registry writes it as `./path`;
  /// anything that could leave the directory is refused.
  pub fn command_path(&self) -> Option<std::path::PathBuf> {
    let relative = self
      .cmd
      .strip_prefix("./")
      .or_else(|| self.cmd.strip_prefix(".\\"))?;
    let path = std::path::Path::new(relative);
    let mut components = path.components().peekable();
    components.peek()?;
    components
      .all(|component| matches!(component, std::path::Component::Normal(_)))
      .then(|| path.to_path_buf())
  }

  fn is_installable(&self) -> bool {
    self.asset_kind().is_some() && self.command_path().is_some()
  }
}

/// Registry target keys for this machine, best first.
pub fn current_platform_keys() -> &'static [&'static str] {
  static KEYS: std::sync::OnceLock<&'static [&'static str]> = std::sync::OnceLock::new();
  KEYS.get_or_init(|| {
    platform_keys(
      std::env::consts::OS,
      std::env::consts::ARCH,
      host_uses_musl(),
    )
  })
}

pub(crate) fn platform_keys(os: &str, arch: &str, musl: bool) -> &'static [&'static str] {
  match (os, arch, musl) {
    ("macos", "aarch64", _) => &["darwin-aarch64"],
    ("macos", "x86_64", _) => &["darwin-x86_64"],
    ("windows", "aarch64", _) => &["windows-aarch64"],
    ("windows", "x86_64", _) => &["windows-x86_64"],
    ("linux", "aarch64", false) => &["linux-aarch64"],
    ("linux", "x86_64", false) => &["linux-x86_64"],
    // Not every agent publishes a musl build, and the glibc one may still run
    // through a compatibility layer, so it stays as a fallback.
    ("linux", "aarch64", true) => &["linux-aarch64-musl", "linux-aarch64"],
    ("linux", "x86_64", true) => &["linux-x86_64-musl", "linux-x86_64"],
    _ => &[],
  }
}

fn host_uses_musl() -> bool {
  cfg!(target_os = "linux")
    && std::fs::read_dir("/lib").is_ok_and(|entries| {
      entries
        .filter_map(Result::ok)
        .any(|entry| entry.file_name().to_string_lossy().starts_with("ld-musl-"))
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryAgent {
  pub id: AgentId,
  pub name: String,
  pub version: String,
  pub description: String,
  pub icon: Option<String>,
  pub repository: Option<String>,
  pub website: Option<String>,
  pub distribution: Distribution,
}

impl RegistryAgent {
  /// Whether Reviu can launch this agent on this machine.
  pub fn is_runnable(&self) -> bool {
    match &self.distribution {
      Distribution::Command { .. } => true,
      Distribution::Binary { .. } => self.binary_target().is_some(),
    }
  }

  /// The download for this machine, when the agent ships one Reviu can install.
  pub fn binary_target(&self) -> Option<&BinaryTarget> {
    self.binary_target_for(current_platform_keys())
  }

  pub(crate) fn binary_target_for(&self, platform_keys: &[&str]) -> Option<&BinaryTarget> {
    let Distribution::Binary { targets } = &self.distribution else {
      return None;
    };
    platform_keys
      .iter()
      .find_map(|key| targets.iter().find(|target| target.triple == *key))
      .filter(|target| target.is_installable())
  }

  pub fn display_name(&self) -> &str {
    match self.id.as_str() {
      "claude-acp" => "Claude Code",
      "deepagents" => "Deep Agents",
      "fast-agent" => "Fast Agent",
      "glm-acp-agent" => "GLM",
      "pi-acp" => "Pi",
      _ => &self.name,
    }
  }

  /// The program and args to spawn, for an agent run through a package
  /// runner. Binary agents resolve theirs once installed.
  pub fn command(&self) -> Option<(String, Vec<String>)> {
    let Distribution::Command {
      runner,
      package,
      args,
      ..
    } = &self.distribution
    else {
      return None;
    };
    let mut argv: Vec<String> = runner.runner_args().iter().map(|a| a.to_string()).collect();
    argv.push(package.clone());
    argv.extend(args.iter().cloned());
    Some((runner.program().to_string(), argv))
  }

  /// The third-party CLI the adapter drives, which the registry does not
  /// describe. Adapters that bundle their agent need nothing extra on PATH.
  pub fn required_cli(&self) -> Option<&'static str> {
    REQUIRED_CLIS
      .iter()
      .find(|(id, _)| *id == self.id.as_str())
      .map(|(_, cli)| *cli)
  }

  pub fn install_hint(&self) -> String {
    if matches!(self.distribution, Distribution::Binary { .. }) {
      return format!(
        "Reviu downloads it on first launch. See {}.",
        self.homepage()
      );
    }
    match self.required_cli() {
      Some(cli) => format!(
        "Requires Node.js and the `{cli}` CLI on PATH. See {}.",
        self.homepage()
      ),
      None => format!(
        "Requires Node.js. The package is fetched on first run. See {}.",
        self.homepage()
      ),
    }
  }

  /// Where to send someone whose agent will not start. The registry carries a
  /// site or a repo for every agent; the protocol page is the last resort.
  pub fn homepage(&self) -> &str {
    self
      .website
      .as_deref()
      .or(self.repository.as_deref())
      .unwrap_or("https://agentclientprotocol.com")
  }

  pub fn env(&self) -> &[(String, String)] {
    match &self.distribution {
      Distribution::Command { env, .. } => env,
      Distribution::Binary { .. } => self
        .binary_target()
        .map_or(&[], |target| target.env.as_slice()),
    }
  }
}

/// Adapters that shell out to a separate agent CLI rather than bundling it.
/// Verified against each package's dependencies; a wrong entry here turns into
/// a false "not installed", so only add an id after checking.
const REQUIRED_CLIS: &[(&str, &str)] = &[("pi-acp", "pi")];

#[derive(Deserialize)]
struct RawRegistry {
  #[serde(default)]
  agents: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct RawCommand {
  package: String,
  #[serde(default)]
  args: Vec<String>,
  #[serde(default)]
  env: std::collections::BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct RawBinaryTarget {
  archive: String,
  cmd: String,
  #[serde(default)]
  args: Vec<String>,
  #[serde(default)]
  env: std::collections::BTreeMap<String, String>,
  #[serde(default)]
  sha256: Option<String>,
}

/// Parse a registry document, skipping entries we cannot understand rather
/// than failing the whole list: one bad agent must not hide the other 37.
pub fn parse_registry(json: &str) -> anyhow::Result<Vec<RegistryAgent>> {
  let raw: RawRegistry = serde_json::from_str(json)?;
  Ok(raw.agents.iter().filter_map(parse_agent).collect())
}

fn parse_agent(value: &serde_json::Value) -> Option<RegistryAgent> {
  let id = value.get("id")?.as_str()?;
  if !is_safe_id(id) {
    return None;
  }
  let distribution = parse_distribution(value.get("distribution")?)?;
  Some(RegistryAgent {
    id: AgentId::new(id),
    name: string_field(value, "name").unwrap_or_else(|| id.to_string()),
    version: string_field(value, "version").unwrap_or_default(),
    description: string_field(value, "description").unwrap_or_default(),
    icon: string_field(value, "icon"),
    repository: string_field(value, "repository"),
    website: string_field(value, "website"),
    distribution,
  })
}

fn string_field(value: &serde_json::Value, key: &str) -> Option<String> {
  value.get(key)?.as_str().map(str::to_string)
}

fn parse_distribution(value: &serde_json::Value) -> Option<Distribution> {
  for (key, runner) in [("npx", Runner::Npx), ("uvx", Runner::Uvx)] {
    if let Some(raw) = value.get(key)
      && let Ok(command) = serde_json::from_value::<RawCommand>(raw.clone())
    {
      return Some(Distribution::Command {
        runner,
        package: command.package,
        args: command.args,
        env: command.env.into_iter().collect(),
      });
    }
  }

  let binary = value.get("binary")?.as_object()?;
  let targets: Vec<BinaryTarget> = binary
    .iter()
    .filter_map(|(triple, raw)| {
      let target: RawBinaryTarget = serde_json::from_value(raw.clone()).ok()?;
      Some(BinaryTarget {
        triple: triple.clone(),
        archive: target.archive,
        cmd: target.cmd,
        args: target.args,
        env: target.env.into_iter().collect(),
        sha256: target.sha256,
      })
    })
    .collect();
  (!targets.is_empty()).then_some(Distribution::Binary { targets })
}

/// Registry ids reach the filesystem (icon cache, state dirs), so anything
/// outside this alphabet is rejected before it can escape a directory.
pub fn is_safe_id(id: &str) -> bool {
  !id.is_empty()
    && id.len() <= 64
    && id
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    && !id.starts_with('.')
    && id != ".."
}
