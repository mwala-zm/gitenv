use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::profile::{Profile, SigningFormat};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    pub name: Option<String>,
    pub email: Option<String>,
    pub signing_key: Option<String>,
    pub ssh_command: Option<String>,
    pub signing_format: Option<SigningFormat>,
    pub sign_commits: Option<bool>,
    pub settings: BTreeMap<String, String>,
}

/// Writes a config key the way `git config --list` prints it: section and
/// variable name lowercased, any subsection in between left alone.
pub fn normalize_key(key: &str) -> String {
    let Some(first) = key.find('.') else {
        return key.to_ascii_lowercase();
    };
    let last = key.rfind('.').unwrap_or(first);
    if first == last {
        return key.to_ascii_lowercase();
    }
    format!(
        "{}{}{}",
        key[..first].to_ascii_lowercase(),
        &key[first..=last],
        key[last + 1..].to_ascii_lowercase()
    )
}

/// `name` as git writes it into a commit, without the characters it drops
/// from both ends.
pub fn as_git_writes(name: &str) -> &str {
    name.trim_matches(|c: char| {
        c <= ' ' || matches!(c, ',' | ':' | ';' | '<' | '>' | '"' | '\\' | '\'')
    })
}

pub fn git_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" | "" => Some(false),
        _ => None,
    }
}

impl Identity {
    /// Whether the identity satisfies `profile`: name, email
    /// (case-insensitively, as hosts compare them) and every setting the
    /// profile pins. An unset gpg.format satisfies openpgp, git's default, and
    /// an unset commit.gpgsign is off.
    pub fn matches(&self, profile: &Profile) -> bool {
        let name_ok = self.name.as_deref() == Some(profile.user_name.as_str());
        let email_ok = self
            .email
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case(&profile.email));
        let key_ok = match &profile.signing_key {
            Some(key) => self.signing_key.as_deref() == Some(key.as_str()),
            None => true,
        };
        let ssh_ok = match &profile.ssh_key {
            Some(key) => self.ssh_command.as_deref() == Some(ssh_command(key).as_str()),
            None => true,
        };
        let format_ok = match profile.signing_format {
            Some(want) => self.signing_format.unwrap_or(SigningFormat::Openpgp) == want,
            None => true,
        };
        let sign_ok = match profile.sign_commits {
            Some(want) => self.sign_commits.unwrap_or(false) == want,
            None => true,
        };
        let extra_ok = profile
            .git
            .iter()
            .all(|(k, v)| self.settings.get(&normalize_key(k)) == Some(v));
        name_ok && email_ok && key_ok && ssh_ok && format_ok && sign_ok && extra_ok
    }
}

pub const HISTORY_DEPTH: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Author {
    pub name: String,
    pub email: String,
    pub commits: usize,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Repo {
    pub root: PathBuf,
    pub remote: Option<String>,
    pub effective: Identity,
    pub local: Identity,
    pub authors: Vec<Author>,
}

impl Repo {
    pub fn identity_source(&self) -> &'static str {
        if author_env("GIT_AUTHOR_NAME").is_some() || author_env("GIT_AUTHOR_EMAIL").is_some() {
            "the GIT_AUTHOR_* environment variables"
        } else if self.local.name.is_none()
            && self.local.email.is_none()
            && self.effective.name.is_none()
            && self.effective.email.is_none()
        {
            "nowhere: no name or email is set"
        } else if self.local.name.is_some() || self.local.email.is_some() {
            "this repo's config"
        } else if self.effective.email.is_none() && author_env("EMAIL").is_some() {
            "the EMAIL environment variable"
        } else {
            "global config"
        }
    }

    /// The remote URLs rules are matched against: `origin` when there is one,
    /// else every remote, so a clone whose only remote is `upstream` is still
    /// claimed.
    pub fn rule_remotes(&self) -> Vec<&str> {
        let all = remote_urls(&self.effective.settings);
        if all.is_empty() || self.effective.settings.contains_key("remote.origin.url") {
            return self.remote.as_deref().into_iter().collect();
        }
        all
    }

    pub fn commits_inspected(&self) -> usize {
        self.authors.iter().map(|a| a.commits).sum()
    }

    pub fn split_authors(&self) -> Vec<&Author> {
        self.authors
            .iter()
            .filter(|a| !a.aliases.is_empty())
            .collect()
    }

    pub fn foreign_authors(&self, reference: Option<&str>) -> Vec<&Author> {
        self.authors
            .iter()
            .filter(|a| !reference.is_some_and(|r| a.email.eq_ignore_ascii_case(r)))
            .collect()
    }
}

pub fn discover(dir: &Path) -> Result<Option<Repo>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("running git; is it installed and on PATH?")?;
    if !output.status.success() {
        return Ok(None);
    }
    let root = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    Ok(open(root, HISTORY_DEPTH))
}

/// Reads the repository whose top level is `root`, and the authors of its last
/// `history` commits, from one `git config --list --show-scope`; `None` if it
/// is not a repository. With no local config at all git is asked, since the
/// file may just be empty. Worktree config counts as the repo's own.
/// GIT_AUTHOR_NAME, GIT_AUTHOR_EMAIL and EMAIL override config as they do for
/// git, which sets the author ones for hooks, so a hook sees the real author.
pub fn open(root: PathBuf, history: usize) -> Option<Repo> {
    let entries = rewrite_remote_urls(config_list(&root, &["--show-scope"]));
    if !entries.iter().any(|(scope, ..)| scope == "local") && !is_repo(&root) {
        return None;
    }
    let own = |scope: &str| scope == "local" || scope == "worktree";
    let all = || entries.iter().map(|(_, k, v)| (k.clone(), v.clone()));
    let mut effective = identity_from(all().collect());
    if let Some(name) = author_env("GIT_AUTHOR_NAME") {
        effective.name = Some(name);
    }
    if let Some(email) = author_env("GIT_AUTHOR_EMAIL") {
        effective.email = Some(email);
    } else if effective.email.is_none() {
        effective.email = author_env("EMAIL");
    }
    let local = identity_from(
        entries
            .iter()
            .filter(|(scope, ..)| own(scope))
            .map(|(_, k, v)| (k.clone(), v.clone()))
            .collect(),
    );
    Some(Repo {
        remote: effective
            .settings
            .get("remote.origin.url")
            .map(String::as_str)
            .or_else(|| remote_urls(&effective.settings).first().copied())
            .map(Into::into),
        effective,
        local,
        authors: if history > 0 {
            recent_authors(&root, history)
        } else {
            Vec::new()
        },
        root,
    })
}

fn author_env(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|v| !v.trim().is_empty())
}

fn is_repo(root: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--git-dir"])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Applies `url.<base>.insteadOf` to remote URLs as git does: the longest
/// matching prefix is replaced by its base.
fn rewrite_remote_urls(entries: Vec<(String, String, String)>) -> Vec<(String, String, String)> {
    let rewrites: Vec<(String, String)> = entries
        .iter()
        .filter_map(|(_, k, v)| {
            let base = k.strip_prefix("url.")?.strip_suffix(".insteadof")?;
            Some((base.to_string(), v.clone()))
        })
        .collect();
    if rewrites.is_empty() {
        return entries;
    }
    entries
        .into_iter()
        .map(|(scope, key, value)| {
            if !(key.starts_with("remote.") && key.ends_with(".url")) {
                return (scope, key, value);
            }
            let best = rewrites
                .iter()
                .filter(|(_, prefix)| value.starts_with(prefix.as_str()))
                .max_by_key(|(_, prefix)| prefix.len());
            let value = match best {
                Some((base, prefix)) => format!("{base}{}", &value[prefix.len()..]),
                None => value,
            };
            (scope, key, value)
        })
        .collect()
}

fn remote_urls(settings: &BTreeMap<String, String>) -> Vec<&str> {
    settings
        .iter()
        .filter(|(k, _)| k.starts_with("remote.") && k.ends_with(".url"))
        .map(|(_, v)| v.as_str())
        .collect()
}

pub fn recent_authors(root: &Path, depth: usize) -> Vec<Author> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["log", "-n", &depth.to_string(), "--format=%ae%x09%aN"])
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let mut authors: Vec<Author> = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some((email, name)) = line.split_once('\t') else {
            continue;
        };
        match authors
            .iter_mut()
            .find(|a| a.email.eq_ignore_ascii_case(email))
        {
            Some(a) => {
                a.commits += 1;
                if a.name != name && !a.aliases.iter().any(|n| n == name) {
                    a.aliases.push(name.to_string());
                }
            }
            None => authors.push(Author {
                name: name.to_string(),
                email: email.to_string(),
                commits: 1,
                aliases: Vec::new(),
            }),
        }
    }
    authors.sort_by_key(|a| std::cmp::Reverse(a.commits));
    authors
}

pub fn global_identity() -> Identity {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    read_identity(&cwd, &["--global"])
}

/// Whether git accepts `key`: `section.name` or `section.subsection.name`, with
/// section and name made of letters, digits and `-`, and the name starting with
/// a letter.
pub fn valid_key(key: &str) -> bool {
    let (Some(first), Some(last)) = (key.find('.'), key.rfind('.')) else {
        return false;
    };
    let section = &key[..first];
    let name = &key[last + 1..];
    let word = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    word(section)
        && word(name)
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && !key[first..=last].contains(['\n', '\0'])
}

/// Why git would still not commit as `profile` after it was applied to the
/// repository at `root`: worktree config or the environment wins over local
/// config. `None` when it would.
pub fn still_overridden(root: &Path, profile: &Profile) -> Option<String> {
    let repo = open(root.to_path_buf(), 0)?;
    if repo.effective.matches(profile) {
        return None;
    }
    Some(format!(
        "git still commits as {} <{}> from {}",
        repo.effective.name.as_deref().unwrap_or("(no name)"),
        repo.effective.email.as_deref().unwrap_or("(no email)"),
        repo.identity_source()
    ))
}

/// Writes the profile into the repo's local config and unsets the identity keys
/// it leaves out. Every extra key is checked first, so a bad one cannot leave
/// the repo half on one profile and half on another.
pub fn apply(repo: &Repo, profile: &Profile) -> Result<()> {
    if let Some(bad) = profile.git.keys().find(|k| !valid_key(k)) {
        bail!(
            "profile '{}' has '{bad}' under [profiles.git], which is not a git config key",
            profile.name
        );
    }
    config_set(&repo.root, "user.name", &profile.user_name)?;
    config_set(&repo.root, "user.email", &profile.email)?;
    match &profile.signing_key {
        Some(key) => config_set(&repo.root, "user.signingkey", key)?,
        None => config_unset(&repo.root, "user.signingkey")?,
    }
    match &profile.ssh_key {
        Some(key) => config_set(&repo.root, "core.sshCommand", &ssh_command(key))?,
        None => config_unset(&repo.root, "core.sshCommand")?,
    }
    match profile.signing_format {
        Some(format) => config_set(&repo.root, "gpg.format", format.as_git())?,
        None => config_unset(&repo.root, "gpg.format")?,
    }
    match profile.sign_commits {
        Some(sign) => config_set(
            &repo.root,
            "commit.gpgsign",
            if sign { "true" } else { "false" },
        )?,
        None => config_unset(&repo.root, "commit.gpgsign")?,
    }
    apply_extra_keys(&repo.root, profile)
}

const MANAGED: &str = "gitenv.managed";
const BACKUP: &str = "gitenv.backup";

/// Writes the profile's `[profiles.git]` keys. The keys gitenv wrote are listed
/// in the multi-valued `gitenv.managed`; those the new profile does not set are
/// removed, and any value the user had there first, kept in `gitenv.backup` as
/// `key\nvalue`, is put back.
fn apply_extra_keys(root: &Path, profile: &Profile) -> Result<()> {
    let wanted: Vec<String> = profile.git.keys().map(|k| normalize_key(k)).collect();
    let managed: Vec<String> = config_get_all(root, MANAGED)
        .iter()
        .map(|k| normalize_key(k))
        .collect();
    let mut backups: Vec<(String, String)> = config_get_all(root, BACKUP)
        .iter()
        .filter_map(|entry| {
            let (k, v) = entry.split_once('\n')?;
            Some((k.to_string(), v.to_string()))
        })
        .collect();

    for key in managed.iter().filter(|k| !wanted.contains(k)) {
        config_unset_all(root, key)?;
        for (_, value) in backups.iter().filter(|(k, _)| k == key) {
            config_add(root, key, value)?;
        }
        backups.retain(|(k, _)| k != key);
    }
    for key in wanted.iter().filter(|k| !managed.contains(k)) {
        for value in config_get_all(root, key) {
            backups.push((key.clone(), value));
        }
    }

    config_unset_all(root, BACKUP)?;
    for (key, value) in &backups {
        config_add(root, BACKUP, &format!("{key}\n{value}"))?;
    }
    config_unset_all(root, MANAGED)?;
    for (key, value) in &profile.git {
        config_set(root, key, value)?;
        config_add(root, MANAGED, key)?;
    }
    Ok(())
}

/// The `core.sshCommand` that makes git offer `key` and nothing else. The path
/// is single-quoted for the shell git runs it through, and a leading `~` is
/// expanded here because the quotes stop the shell from doing it.
pub fn ssh_command(key: &Path) -> String {
    let path = expand_tilde(key).display().to_string();
    format!("ssh -i {} -o IdentitiesOnly=yes", shell_quote(&path))
}

pub fn expand_tilde(path: &Path) -> PathBuf {
    let Ok(rest) = path.strip_prefix("~") else {
        return path.to_path_buf();
    };
    match directories::UserDirs::new() {
        Some(dirs) => dirs.home_dir().join(rest),
        None => path.to_path_buf(),
    }
}

pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn read_identity(root: &Path, scope: &[&str]) -> Identity {
    identity_from(
        config_list(root, scope)
            .into_iter()
            .map(|(_, k, v)| (k, v))
            .collect(),
    )
}

fn identity_from(settings: BTreeMap<String, String>) -> Identity {
    let get = |key: &str| settings.get(key).filter(|v| !v.is_empty()).cloned();
    Identity {
        name: get("user.name"),
        email: get("user.email"),
        signing_key: get("user.signingkey"),
        ssh_command: get("core.sshcommand"),
        signing_format: get("gpg.format").and_then(|s| SigningFormat::parse(&s)),
        sign_commits: get("commit.gpgsign").and_then(|s| git_bool(&s)),
        settings,
    }
}

/// `(scope, key, value)` per entry, in the order git reads them. `-z` gives
/// `key\nvalue\0` per entry, preceded by `scope\0` with `--show-scope`; a key
/// without `=` has no newline.
fn config_list(root: &Path, args: &[&str]) -> Vec<(String, String, String)> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("config")
        .args(args)
        .args(["--list", "-z"])
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut fields = text.split('\0').filter(|f| !f.is_empty());
    let with_scope = args.contains(&"--show-scope");
    let mut entries = Vec::new();
    while let Some(first) = fields.next() {
        let (scope, entry) = if with_scope {
            match fields.next() {
                Some(entry) => (first, entry),
                None => break,
            }
        } else {
            ("", first)
        };
        let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
        entries.push((scope.to_string(), key.to_string(), value.to_string()));
    }
    entries
}

#[cfg(test)]
fn config_get(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("config")
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if value.is_empty() { None } else { Some(value) }
}

fn config_set(root: &Path, key: &str, value: &str) -> Result<()> {
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["config", "--local", "--replace-all", key, value])
        .status()
        .context("running git config")?;
    if !status.success() {
        bail!("git config --local {key} failed");
    }
    Ok(())
}

/// Every local value of `key`. Each ends in `\0`, and an empty one is kept: an
/// empty credential.helper, for one, clears inherited helpers.
fn config_get_all(root: &Path, key: &str) -> Vec<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["config", "--local", "--get-all", "-z", key])
        .output();
    match output {
        Ok(output) if output.status.success() && !output.stdout.is_empty() => {
            let text = String::from_utf8_lossy(&output.stdout);
            text.strip_suffix('\0')
                .unwrap_or(&text)
                .split('\0')
                .map(str::to_owned)
                .collect()
        }
        _ => Vec::new(),
    }
}

fn config_add(root: &Path, key: &str, value: &str) -> Result<()> {
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["config", "--local", "--add", key, value])
        .status()
        .context("running git config --add")?;
    if !status.success() {
        bail!("git config --local --add {key} failed");
    }
    Ok(())
}

fn config_unset_all(root: &Path, key: &str) -> Result<()> {
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["config", "--local", "--unset-all", key])
        .status()
        .context("running git config --unset-all")?;
    match status.code() {
        Some(0) | Some(5) => Ok(()),
        _ => bail!("git config --local --unset-all {key} failed"),
    }
}

fn config_unset(root: &Path, key: &str) -> Result<()> {
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["config", "--local", "--unset", key])
        .status()
        .context("running git config --unset")?;
    match status.code() {
        Some(0) | Some(5) => Ok(()),
        _ => bail!("git config --local --unset {key} failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(key: Option<&str>) -> Profile {
        Profile {
            name: "p".into(),
            user_name: "Ada".into(),
            email: "ada@example.com".into(),
            signing_key: key.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn matches_on_name_and_email() {
        let id = Identity {
            name: Some("Ada".into()),
            email: Some("ada@example.com".into()),
            ..Default::default()
        };
        assert!(id.matches(&profile(None)));
        assert!(!id.matches(&profile(Some("KEY"))));
    }

    #[test]
    fn ssh_key_must_match_when_profile_sets_one() {
        let mut p = profile(None);
        p.ssh_key = Some("/tmp/id_a".into());
        let mut id = Identity {
            name: Some("Ada".into()),
            email: Some("ada@example.com".into()),
            ssh_command: Some(ssh_command(Path::new("/tmp/id_b"))),
            ..Default::default()
        };
        assert!(!id.matches(&p));
        id.ssh_command = Some(ssh_command(Path::new("/tmp/id_a")));
        assert!(id.matches(&p));
        id.ssh_command = None;
        assert!(!id.matches(&p));
    }

    #[test]
    fn ssh_command_quotes_the_path_and_expands_home() {
        assert_eq!(
            ssh_command(Path::new("/tmp/my key")),
            "ssh -i '/tmp/my key' -o IdentitiesOnly=yes"
        );
        assert_eq!(
            ssh_command(Path::new("/tmp/it's")),
            r"ssh -i '/tmp/it'\''s' -o IdentitiesOnly=yes"
        );
        let home = directories::UserDirs::new()
            .unwrap()
            .home_dir()
            .to_path_buf();
        assert_eq!(
            ssh_command(Path::new("~/.ssh/id_acme")),
            format!(
                "ssh -i '{}' -o IdentitiesOnly=yes",
                home.join(".ssh/id_acme").display()
            )
        );
    }

    #[test]
    fn apply_writes_local_config_and_discover_reads_it_back() {
        let dir = std::env::temp_dir().join(format!("gitenv-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&dir)
                .arg("init")
                .arg("-q")
                .status()
                .unwrap()
                .success()
        );

        let repo = discover(&dir).unwrap().expect("temp dir should be a repo");
        let mut p = profile(Some("KEY123"));
        p.ssh_key = Some("/tmp/id_test".into());
        p.signing_format = Some(SigningFormat::Ssh);
        p.sign_commits = Some(true);
        p.git.insert(
            "url.git@github.com:acme/.insteadOf".into(),
            "https://github.com/acme/".into(),
        );
        apply(&repo, &p).unwrap();

        let repo = discover(&dir).unwrap().unwrap();
        assert_eq!(repo.local.name.as_deref(), Some("Ada"));
        assert_eq!(repo.local.email.as_deref(), Some("ada@example.com"));
        assert_eq!(repo.local.signing_key.as_deref(), Some("KEY123"));
        assert_eq!(repo.local.signing_format, Some(SigningFormat::Ssh));
        assert_eq!(repo.local.sign_commits, Some(true));
        assert_eq!(
            repo.local
                .settings
                .get("url.git@github.com:acme/.insteadof")
                .map(String::as_str),
            Some("https://github.com/acme/")
        );
        assert!(repo.effective.matches(&p));
        p.git
            .insert("url.git@github.com:acme/.insteadOf".into(), "other".into());
        assert!(!repo.effective.matches(&p), "extra key with another value");
        assert_eq!(
            config_get(&dir, &["--local", "--get", "core.sshCommand"]).as_deref(),
            Some("ssh -i '/tmp/id_test' -o IdentitiesOnly=yes")
        );

        p.git.insert("pull.rebase".into(), "true".into());
        apply(&repo, &p).unwrap();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["config", "--local", "core.editor", "vim"])
                .status()
                .unwrap()
                .success()
        );
        let mut other = profile(None);
        other.git.insert("Pull.Rebase".into(), "false".into());
        apply(&repo, &other).unwrap();
        assert!(
            config_get(
                &dir,
                &["--local", "--get", "url.git@github.com:acme/.insteadOf"]
            )
            .is_none()
        );
        assert_eq!(
            config_get(&dir, &["--local", "--get", "pull.rebase"]).as_deref(),
            Some("false")
        );
        assert_eq!(config_get_all(&dir, MANAGED), vec!["Pull.Rebase"]);
        assert_eq!(
            config_get(&dir, &["--local", "--get", "core.editor"]).as_deref(),
            Some("vim")
        );

        apply(&repo, &profile(None)).unwrap();
        let repo = discover(&dir).unwrap().unwrap();
        assert!(config_get(&dir, &["--local", "--get", "pull.rebase"]).is_none());
        assert!(config_get_all(&dir, MANAGED).is_empty());
        assert!(repo.local.signing_key.is_none());
        assert!(config_get(&dir, &["--local", "--get", "core.sshCommand"]).is_none());
        assert!(repo.local.signing_format.is_none());
        assert!(repo.local.sign_commits.is_none());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recent_authors_counts_who_made_the_last_commits() {
        let dir = std::env::temp_dir().join(format!("gitenv-authors-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&dir)
                    .args(args)
                    .env("GIT_COMMITTER_NAME", "C")
                    .env("GIT_COMMITTER_EMAIL", "c@example.com")
                    .status()
                    .unwrap()
                    .success()
            );
        };
        git(&["init", "-q"]);
        let repo = discover(&dir).unwrap().unwrap();
        assert!(repo.authors.is_empty(), "no commits yet");
        assert_eq!(repo.commits_inspected(), 0);

        git(&[
            "-c",
            "user.name=Ada",
            "-c",
            "user.email=ada@acme.example",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "one",
        ]);
        git(&[
            "-c",
            "user.name=Ada",
            "-c",
            "user.email=ada@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "two",
        ]);
        git(&[
            "-c",
            "user.name=Ada",
            "-c",
            "user.email=ada@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "three",
        ]);
        git(&[
            "-c",
            "user.name=ada",
            "-c",
            "user.email=Ada@Example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "four",
        ]);
        git(&["config", "--local", "user.email", "ada@acme.example"]);
        git(&["config", "--local", "user.name", "Ada"]);

        let repo = discover(&dir).unwrap().unwrap();
        assert_eq!(repo.commits_inspected(), 4);
        assert_eq!(repo.authors[0].email, "Ada@Example.com");
        assert_eq!(repo.authors[0].commits, 3);
        assert_eq!(repo.authors[0].name, "ada");
        assert_eq!(repo.authors[0].aliases, ["Ada"]);
        assert_eq!(repo.split_authors().len(), 1);
        let foreign = repo.foreign_authors(repo.effective.email.as_deref());
        assert_eq!(foreign.len(), 1);
        assert_eq!(foreign[0].email, "Ada@Example.com");
        assert!(repo.foreign_authors(Some("ADA@example.com")).len() == 1);
        assert_eq!(repo.foreign_authors(None).len(), 2);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn signing_format_and_gpgsign_count_towards_the_match() {
        let mut p = profile(Some("~/.ssh/id.pub"));
        p.signing_format = Some(SigningFormat::Ssh);
        p.sign_commits = Some(true);
        let mut id = Identity {
            name: Some("Ada".into()),
            email: Some("ada@example.com".into()),
            signing_key: Some("~/.ssh/id.pub".into()),
            ..Default::default()
        };
        assert!(
            !id.matches(&p),
            "unset format is openpgp, unset gpgsign is off"
        );
        id.signing_format = Some(SigningFormat::Ssh);
        assert!(!id.matches(&p), "still not signing");
        id.sign_commits = Some(true);
        assert!(id.matches(&p));

        p.signing_format = Some(SigningFormat::Openpgp);
        id.signing_format = None;
        assert!(id.matches(&p));
    }

    #[test]
    fn keys_are_normalised_like_git_prints_them() {
        assert_eq!(normalize_key("User.Name"), "user.name");
        assert_eq!(
            normalize_key("URL.git@GitHub.com:Acme/.insteadOf"),
            "url.git@GitHub.com:Acme/.insteadof"
        );
        assert_eq!(normalize_key("core"), "core");
    }

    #[test]
    fn git_booleans() {
        assert_eq!(git_bool("yes"), Some(true));
        assert_eq!(git_bool("TRUE"), Some(true));
        assert_eq!(git_bool("0"), Some(false));
        assert_eq!(git_bool("maybe"), None);
    }

    #[test]
    fn wrong_email_does_not_match() {
        let id = Identity {
            name: Some("Ada".into()),
            email: Some("ada@other.example".into()),
            ..Default::default()
        };
        assert!(!id.matches(&profile(None)));
    }

    #[test]
    fn rules_see_every_remote_when_there_is_no_origin() {
        let mut repo = Repo {
            root: "/r".into(),
            remote: Some("git@github.com:ada/api.git".into()),
            effective: Identity::default(),
            local: Identity::default(),
            authors: Vec::new(),
        };
        assert_eq!(repo.rule_remotes(), vec!["git@github.com:ada/api.git"]);

        let settings = &mut repo.effective.settings;
        settings.insert(
            "remote.origin.url".into(),
            "git@github.com:ada/api.git".into(),
        );
        settings.insert(
            "remote.upstream.url".into(),
            "git@github.com:acme/api.git".into(),
        );
        assert_eq!(repo.rule_remotes(), vec!["git@github.com:ada/api.git"]);

        repo.effective.settings.remove("remote.origin.url");
        repo.effective.settings.insert(
            "remote.my.fork.url".into(),
            "git@github.com:ada/fork.git".into(),
        );
        assert_eq!(
            repo.rule_remotes(),
            vec!["git@github.com:ada/fork.git", "git@github.com:acme/api.git"]
        );
    }

    #[test]
    fn insteadof_rewrites_remote_urls() {
        let e = |s: &str, k: &str, v: &str| (s.to_string(), k.to_string(), v.to_string());
        let out = rewrite_remote_urls(vec![
            e("global", "url.git@github.com:.insteadof", "gh:"),
            e("global", "url.git@github.com:acme/.insteadof", "gh:acme/"),
            e("local", "remote.origin.url", "gh:acme/api"),
            e("local", "remote.fork.url", "gh:ada/api"),
            e("local", "remote.other.url", "https://example.com/x"),
        ]);
        assert_eq!(out[2].2, "git@github.com:acme/api");
        assert_eq!(out[3].2, "git@github.com:ada/api");
        assert_eq!(out[4].2, "https://example.com/x");
    }

    #[test]
    fn email_case_does_not_matter() {
        let id = Identity {
            name: Some("Ada".into()),
            email: Some("ADA@Example.com".into()),
            ..Default::default()
        };
        assert!(id.matches(&profile(None)));
    }

    #[test]
    fn worktree_config_counts_and_empty_config_is_still_a_repo() {
        let dir = std::env::temp_dir().join(format!("gitenv-wt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&dir)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            )
        };
        git(&["init", "-q"]);
        git(&["config", "extensions.worktreeConfig", "true"]);
        git(&["config", "--worktree", "user.email", "wt@example.com"]);
        let repo = discover(&dir).unwrap().unwrap();
        assert_eq!(repo.local.email.as_deref(), Some("wt@example.com"));

        std::fs::write(dir.join(".git/config"), "").unwrap();
        assert!(open(dir.clone(), 0).is_some());
        assert!(open(std::env::temp_dir(), 0).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn switching_profiles_restores_what_the_user_had() {
        let dir = std::env::temp_dir().join(format!("gitenv-backup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&dir)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            )
        };
        git(&["init", "-q"]);
        git(&["config", "pull.rebase", "false"]);
        git(&["config", "--add", "credential.helper", ""]);
        git(&["config", "--add", "credential.helper", "osxkeychain"]);
        git(&["config", "--add", "user.signingkey", "A"]);
        git(&["config", "--add", "user.signingkey", "B"]);

        let mut acme = profile(Some("ACMEKEY"));
        acme.git.insert("Pull.Rebase".into(), "true".into());
        acme.git.insert("credential.helper".into(), "store".into());
        let repo = discover(&dir).unwrap().unwrap();
        apply(&repo, &acme).unwrap();
        let all = |key: &str| config_get_all(&dir, key);
        assert_eq!(all("pull.rebase"), vec!["true"]);
        assert_eq!(all("credential.helper"), vec!["store"]);
        assert_eq!(
            all("user.signingkey"),
            vec!["ACMEKEY"],
            "multi-valued key replaced"
        );

        apply(&repo, &acme).unwrap();
        apply(&repo, &profile(None)).unwrap();
        assert_eq!(all("pull.rebase"), vec!["false"]);
        assert_eq!(all("credential.helper"), vec!["", "osxkeychain"]);
        assert!(all(BACKUP).is_empty());
        assert!(all(MANAGED).is_empty());

        let mut bad = profile(None);
        bad.git.insert("core".into(), "x".into());
        bad.email = "changed@example.com".into();
        assert!(
            apply(&repo, &bad)
                .unwrap_err()
                .to_string()
                .contains("not a git config key")
        );
        assert_eq!(
            all("user.email"),
            vec!["ada@example.com"],
            "nothing written"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn config_keys_are_checked_like_git_does() {
        for good in [
            "pull.rebase",
            "url.git@github.com:acme/.insteadOf",
            "a-b.c-d",
            "x.y z.w",
        ] {
            assert!(valid_key(good), "{good}");
        }
        for bad in [
            "core",
            "my_sec.key",
            "core.ssh command",
            "core.1x",
            ".x",
            "x.",
            "",
        ] {
            assert!(!valid_key(bad), "{bad}");
        }
    }
}
