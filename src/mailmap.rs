use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};

use crate::cmd;
use crate::git;
use crate::profile::Config;

pub const FILE: &str = ".mailmap";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Split {
    pub email: String,
    pub names: Vec<(String, usize)>,
    pub keep: String,
    pub profile: Option<String>,
}

impl Split {
    pub fn line(&self) -> String {
        format!("{} <{}>", self.keep, self.email)
    }
}

/// The emails in `log` that appear under more than one author name, most
/// commits first. `log` holds one `email<TAB>name` line per commit, newest
/// first. Emails are compared without case, as git's mailmap does. The name
/// to keep is the one a profile with that email sets, else the name with the
/// most commits, the most recent of them on a tie.
pub fn group(log: &str, config: &Config) -> Vec<Split> {
    let mut seen: Vec<(String, Vec<(String, usize)>)> = Vec::new();
    for line in log.lines() {
        let Some((email, name)) = line.split_once('\t') else {
            continue;
        };
        if email.is_empty() || name.is_empty() {
            continue;
        }
        let names = match seen.iter().position(|(e, _)| e.eq_ignore_ascii_case(email)) {
            Some(i) => &mut seen[i].1,
            None => {
                seen.push((email.to_string(), Vec::new()));
                &mut seen.last_mut().unwrap().1
            }
        };
        match names.iter_mut().find(|(n, _)| n == name) {
            Some((_, commits)) => *commits += 1,
            None => names.push((name.to_string(), 1)),
        }
    }
    let mut splits: Vec<Split> = seen
        .into_iter()
        .filter(|(_, names)| names.len() > 1)
        .map(|(email, mut names)| {
            names.sort_by_key(|(_, commits)| std::cmp::Reverse(*commits));
            let owner = config
                .profiles
                .iter()
                .find(|p| p.email.eq_ignore_ascii_case(&email));
            Split {
                keep: match owner {
                    Some(p) => git::as_git_writes(&p.user_name).to_string(),
                    None => names[0].0.clone(),
                },
                profile: owner.map(|p| p.name.clone()),
                email,
                names,
            }
        })
        .collect();
    splits.sort_by_key(|s| std::cmp::Reverse(s.names.iter().map(|(_, c)| c).sum::<usize>()));
    splits
}

/// The emails with more than one author name anywhere in the history of
/// `root`, over every branch and tag, after the mailmap git already reads
/// there. An email the mailmap brings down to one name is not listed.
pub fn splits(root: &Path, config: &Config) -> Result<Vec<Split>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["log", "--all", "--format=%aE%x09%aN"])
        .output()
        .context("running git log")?;
    if !output.status.success() {
        bail!(
            "git log failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(group(&String::from_utf8_lossy(&output.stdout), config))
}

/// Adds one line per split to the `.mailmap` at the top of the work tree,
/// keeping what the file already holds, and returns its path. Nothing is
/// committed.
pub fn write(root: &Path, splits: &[Split]) -> Result<PathBuf> {
    let path = root.join(FILE);
    let mut text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    for split in splits {
        text.push_str(&split.line());
        text.push('\n');
    }
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

pub fn lines(count: usize) -> String {
    if count == 1 {
        "1 line".into()
    } else {
        format!("{count} lines")
    }
}

pub fn describe(split: &Split) -> Vec<String> {
    let mut out = vec![format!(
        "{} is written under {} names:",
        split.email,
        split.names.len()
    )];
    for (name, commits) in &split.names {
        out.push(format!("  {commits:>5}  {name}"));
    }
    let why = match &split.profile {
        Some(profile) => format!("the name profile '{profile}' sets"),
        None => "the name with the most commits".into(),
    };
    out.push(format!("  keep   {}  ({why})", split.keep));
    out
}

pub fn run(dir: &Path, write_file: bool) -> ExitCode {
    match try_run(dir, write_file) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("gitenv: {err:#}");
            ExitCode::from(2)
        }
    }
}

fn try_run(dir: &Path, write_file: bool) -> Result<ExitCode> {
    let (config, repo) = cmd::load(dir)?;
    let found = splits(&repo.root, &config)?;
    if found.is_empty() {
        println!(
            "gitenv: every author email in {} has one name",
            repo.root.display()
        );
        return Ok(ExitCode::SUCCESS);
    }
    for split in &found {
        println!("{}", describe(split).join("\n"));
    }
    if !write_file {
        eprintln!(
            "gitenv: `gitenv mailmap --write` adds {} to {FILE}, so blame and \
             shortlog show one name each",
            lines(found.len())
        );
        return Ok(ExitCode::from(1));
    }
    let path = write(&repo.root, &found)?;
    let left = splits(&repo.root, &config)?;
    if left.is_empty() {
        println!(
            "gitenv: added {} to {}; commit it so everyone's blame agrees",
            lines(found.len()),
            path.display()
        );
        return Ok(ExitCode::SUCCESS);
    }
    let emails: Vec<&str> = left.iter().map(|s| s.email.as_str()).collect();
    eprintln!(
        "gitenv: added {} to {}, but an older entry there still splits {}",
        lines(found.len()),
        path.display(),
        emails.join(", ")
    );
    Ok(ExitCode::from(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Profile;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn commit(dir: &Path, name: &str, email: &str) {
        git(
            dir,
            &[
                "-c",
                &format!("user.name={name}"),
                "-c",
                &format!("user.email={email}"),
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "work",
            ],
        );
    }

    fn base(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gitenv-mailmap-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        dir
    }

    fn acme() -> Config {
        Config {
            profiles: vec![Profile {
                name: "acme".into(),
                user_name: "Ada Lovelace".into(),
                email: "ada@acme.example".into(),
                ..Default::default()
            }],
        }
    }

    #[test]
    fn one_name_per_email_is_not_a_split() {
        let log = "ada@acme.example\tAda\nbob@acme.example\tAda\nada@acme.example\tAda\n";
        assert!(group(log, &Config::default()).is_empty());
    }

    #[test]
    fn keeps_the_most_used_name_and_the_newest_on_a_tie() {
        let log = "a@x.example\tada\nA@x.example\tAda L\na@x.example\tAda L\n\
                   b@x.example\tNew\nb@x.example\tOld\n";
        let found = group(log, &Config::default());
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].email, "a@x.example");
        assert_eq!(found[0].names, [("Ada L".into(), 2), ("ada".into(), 1)]);
        assert_eq!(found[0].line(), "Ada L <a@x.example>");
        assert_eq!(found[0].profile, None);
        assert_eq!(found[1].line(), "New <b@x.example>");
    }

    #[test]
    fn a_profile_with_the_email_names_who_to_keep() {
        let log = "ada@acme.example\tada\nada@acme.example\tada\nADA@acme.example\tAda L\n";
        let found = group(log, &acme());
        assert_eq!(found[0].keep, "Ada Lovelace");
        assert_eq!(found[0].profile.as_deref(), Some("acme"));
    }

    #[test]
    fn writing_the_mailmap_gives_blame_and_shortlog_one_name() {
        let dir = base("write");
        commit(&dir, "ada", "ada@acme.example");
        commit(&dir, "Ada L", "ada@acme.example");
        commit(&dir, "Bob", "bob@acme.example");
        std::fs::write(dir.join(FILE), "# ours\nBob B <bob@acme.example>").unwrap();

        let found = splits(&dir, &acme()).unwrap();
        assert_eq!(found.len(), 1);
        write(&dir, &found).unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.join(FILE)).unwrap(),
            "# ours\nBob B <bob@acme.example>\nAda Lovelace <ada@acme.example>\n"
        );
        assert!(splits(&dir, &acme()).unwrap().is_empty());
        assert_eq!(
            git(&dir, &["shortlog", "-sn", "HEAD"])
                .lines()
                .map(|l| l.split_once('\t').unwrap().1.to_string())
                .collect::<Vec<_>>(),
            ["Ada Lovelace", "Bob B"]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_repository_without_commits_has_no_splits() {
        let dir = base("empty");
        assert!(splits(&dir, &Config::default()).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
