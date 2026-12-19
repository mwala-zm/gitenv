use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};

use crate::check::{self, Verdict};
use crate::gh;
use crate::git::{self, Repo};
use crate::profile::{Config, Profile};
use crate::rules;

pub fn load(dir: &Path) -> Result<(Config, Repo)> {
    let config = Config::load(&Config::path()?)?;
    let repo = git::discover(dir)?
        .with_context(|| format!("{} is not inside a git repository", dir.display()))?;
    Ok((config, repo))
}

pub fn profiles() -> ExitCode {
    match Config::path().and_then(|path| Config::load(&path)) {
        Ok(config) => {
            for profile in &config.profiles {
                println!("{}", profile.name);
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("gitenv: {err:#}");
            ExitCode::from(2)
        }
    }
}

pub fn apply(name: Option<&str>, dir: &Path) -> ExitCode {
    match try_apply(name, dir) {
        Ok((msg, true)) => {
            println!("{msg}");
            ExitCode::SUCCESS
        }
        Ok((msg, false)) => {
            eprintln!("{msg}");
            ExitCode::from(1)
        }
        Err(err) => {
            eprintln!("gitenv: {err:#}");
            ExitCode::from(2)
        }
    }
}

fn try_apply(name: Option<&str>, dir: &Path) -> Result<(String, bool)> {
    let (config, repo) = load(dir)?;
    let profile = match name {
        Some(name) => named(&config, name)?,
        None => match rules::expected(&config, &repo) {
            Some((profile, _)) => profile,
            None => bail!(
                "no profile rule claims {}; name the profile: gitenv apply <PROFILE>",
                repo.root.display()
            ),
        },
    };
    git::apply(&repo, profile)?;
    let applied = format!(
        "gitenv: applied profile '{}' to {}{}",
        profile.name,
        repo.root.display(),
        gh_note(profile)
    );
    Ok(match git::still_overridden(&repo.root, profile) {
        Some(why) => (format!("{applied}, but {why}"), false),
        None => (applied, true),
    })
}

/// Switches the GitHub CLI to the profile's account and says how it went, as a
/// clause to append to the "applied" message; empty for a profile without one.
pub fn gh_note(profile: &Profile) -> String {
    match gh::switch(profile) {
        Ok(None) => String::new(),
        Ok(Some(account)) => format!("; gh is now {account}"),
        Err(err) => format!("; gh was not switched: {err:#}"),
    }
}

pub fn named<'a>(config: &'a Config, name: &str) -> Result<&'a Profile> {
    config
        .profiles
        .iter()
        .find(|p| p.name == name)
        .with_context(|| {
            let known: Vec<&str> = config.profiles.iter().map(|p| p.name.as_str()).collect();
            if known.is_empty() {
                format!("no profile is named '{name}'; no profiles saved yet")
            } else {
                format!("no profile is named '{name}'; known: {}", known.join(", "))
            }
        })
}

pub fn status(short: bool, dir: &Path) -> ExitCode {
    let (config, repo) = match load(dir) {
        Ok(loaded) => loaded,
        Err(err) => {
            if !short {
                eprintln!("gitenv: {err:#}");
            }
            return ExitCode::from(2);
        }
    };
    let verdict = check::verdict(&config, &repo);
    let text = if short {
        short_status(&verdict)
    } else {
        long_status(&config, &repo, &verdict)
    };
    println!("{text}");
    if verdict.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

pub fn short_status(verdict: &Verdict) -> String {
    match verdict {
        Verdict::Match(name) => name.clone(),
        Verdict::Mismatch { .. } => "?".into(),
        Verdict::WrongProfile {
            expected, actual, ..
        } => format!("{} -> {expected}", actual.as_deref().unwrap_or("?")),
    }
}

pub fn long_status(config: &Config, repo: &Repo, verdict: &Verdict) -> String {
    let show = |v: &Option<String>| v.clone().unwrap_or_else(|| "(not set)".into());
    let mut out = Vec::new();
    out.push(format!("repo         {}", repo.root.display()));
    let remote = repo.remote.as_deref().map(rules::hide_password);
    out.push(format!("remote       {}", show(&remote)));
    out.push(format!("name         {}", show(&repo.effective.name)));
    out.push(format!("email        {}", show(&repo.effective.email)));
    if repo.effective.signing_key.is_some() {
        out.push(format!(
            "signing key  {}",
            show(&repo.effective.signing_key)
        ));
    }
    if let Some(format) = repo.effective.signing_format {
        out.push(format!("signing      {}", format.as_git()));
    }
    if let Some(sign) = repo.effective.sign_commits {
        out.push(format!("sign commits {}", if sign { "yes" } else { "no" }));
    }
    if repo.effective.ssh_command.is_some() {
        out.push(format!(
            "ssh          {}",
            show(&repo.effective.ssh_command)
        ));
    }
    out.push(format!("source       {}", repo.identity_source()));
    let expected = rules::expected(config, repo);
    let reference = match &expected {
        Some((p, _)) => Some(p.email.as_str()),
        None => repo.effective.email.as_deref(),
    };
    let foreign = repo.foreign_authors(reference);
    if repo.commits_inspected() > 0 {
        let line = if foreign.is_empty() {
            format!(
                "history      last {} commits all by {}",
                repo.commits_inspected(),
                reference.unwrap_or("(not set)")
            )
        } else {
            let who: Vec<String> = foreign
                .iter()
                .take(3)
                .map(|a| format!("{} ({})", a.email, a.commits))
                .collect();
            format!(
                "history      {} of the last {} commits by another email: {}",
                foreign.iter().map(|a| a.commits).sum::<usize>(),
                repo.commits_inspected(),
                who.join(", ")
            )
        };
        out.push(line);
    }
    for author in repo.split_authors() {
        out.push(format!(
            "names        {} is written under {} names: {}, {}; see `gitenv mailmap`",
            author.email,
            author.aliases.len() + 1,
            author.name,
            author.aliases.join(", ")
        ));
    }
    out.push(format!(
        "profile      {}",
        config
            .matching(&repo.effective)
            .map(|p| p.name.as_str())
            .unwrap_or("(none)")
    ));
    match expected {
        Some((p, why)) => out.push(format!(
            "rule         '{}' claims this repo ({why})",
            p.name
        )),
        None => out.push("rule         (none)".into()),
    }
    out.push(match verdict {
        Verdict::Match(name) => format!("status       ok, on profile '{name}'"),
        Verdict::Mismatch {
            no_profiles: true, ..
        } => "status       no profiles saved yet".into(),
        Verdict::Mismatch { .. } => "status       matches no saved profile".into(),
        Verdict::WrongProfile { expected, .. } => {
            format!("status       should use profile '{expected}'")
        }
    });
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Identity;
    use crate::profile::Profile;
    use std::path::PathBuf;

    fn setup() -> (Config, Repo) {
        let config = Config {
            profiles: vec![
                Profile {
                    name: "personal".into(),
                    user_name: "Ada".into(),
                    email: "ada@example.com".into(),
                    ..Default::default()
                },
                Profile {
                    name: "acme".into(),
                    user_name: "Ada".into(),
                    email: "ada@acme.example".into(),
                    remotes: vec!["github.com/acme/*".into()],
                    ..Default::default()
                },
            ],
        };
        let repo = Repo {
            root: PathBuf::from("/work/acme/api"),
            remote: Some("git@github.com:acme/api.git".into()),
            effective: Identity {
                name: Some("Ada".into()),
                email: Some("ada@example.com".into()),
                ..Default::default()
            },
            local: Identity::default(),
            authors: Vec::new(),
        };
        (config, repo)
    }

    #[test]
    fn short_status_shows_the_fix() {
        let (config, mut repo) = setup();
        assert_eq!(
            short_status(&check::verdict(&config, &repo)),
            "personal -> acme"
        );
        repo.effective.email = Some("ada@acme.example".into());
        assert_eq!(short_status(&check::verdict(&config, &repo)), "acme");
        repo.effective.email = Some("who@else.example".into());
        assert_eq!(short_status(&check::verdict(&config, &repo)), "? -> acme");
        repo.remote = None;
        assert_eq!(short_status(&check::verdict(&config, &repo)), "?");
    }

    #[test]
    fn long_status_lists_everything() {
        let (config, mut repo) = setup();
        repo.authors = vec![
            git::Author {
                name: "Ada".into(),
                email: "ada@example.com".into(),
                commits: 7,
                aliases: Vec::new(),
            },
            git::Author {
                name: "Ada".into(),
                email: "ada@acme.example".into(),
                commits: 3,
                aliases: Vec::new(),
            },
        ];
        let text = long_status(&config, &repo, &check::verdict(&config, &repo));
        assert!(
            text.contains(
                "history      7 of the last 10 commits by another email: ada@example.com (7)"
            ),
            "{text}"
        );
        assert!(text.contains("repo         /work/acme/api"));
        assert!(text.contains("source       global config"));
        assert!(text.contains("profile      personal"));
        assert!(text.contains("rule         'acme' claims this repo"));
        assert!(text.contains("status       should use profile 'acme'"));
    }
}
