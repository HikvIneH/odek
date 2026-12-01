//! Secluded profiles: a profile's group runs its shells with HOME set to a
//! folder of its own, ~/.config/odek/homes/<profile>, so whatever a tool
//! keeps under home (logins in ~/.railway, ~/.config/gh, ~/.aws, kube
//! contexts, shell history) belongs to that profile alone.
//!
//! What every profile should see the same (shell setup, git and ssh,
//! toolchains, your folders, Claude Code) is linked in from the real home.
//! A link is made only where the folder has nothing yet, so a profile can
//! replace one with its own file, and `private` keeps one out entirely.
//! Folders panes start in are real paths, so they're the same either way.
//!
//! Logins kept in the macOS keychain rather than under home stay shared.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use super::profile::{self, Profile};

/// Linked from the real home into every profile's, where they exist.
pub const SHARED: &[&str] = &[
    // Shell setup.
    ".zshenv",
    ".zprofile",
    ".zshrc",
    ".zlogin",
    ".zlogout",
    ".zsh",
    ".oh-my-zsh",
    ".p10k.zsh",
    ".bashrc",
    ".bash_profile",
    ".profile",
    ".inputrc",
    // Git, ssh, editors.
    ".gitconfig",
    ".gitignore_global",
    ".config/git",
    ".ssh",
    ".gnupg",
    ".vimrc",
    ".vim",
    ".config/nvim",
    // Toolchains and what they've installed.
    ".cargo",
    ".rustup",
    "go",
    ".nvm",
    ".bun",
    ".deno",
    ".pyenv",
    ".rbenv",
    ".local",
    // odek's own settings and profiles, and Claude Code.
    ".config/odek",
    ".claude",
    ".claude.json",
    // The usual folders.
    "Applications",
    "Desktop",
    "Developer",
    "Documents",
    "Downloads",
    "Library",
    "Movies",
    "Music",
    "Pictures",
];

/// Where profiles' homes live: next to the profiles folder.
fn homes_folder() -> Option<PathBuf> {
    Some(profile::folder()?.parent()?.join("homes"))
}

/// The variables to set for `p`'s shells (none when it isn't secluded and
/// sets none). Makes its home and links on the way; a failure there leaves
/// the shells on the real home rather than half secluded.
pub fn env_for(p: &Profile) -> Vec<(OsString, OsString)> {
    let real = std::env::var_os("HOME").map(PathBuf::from);
    let (Some(real), Some(homes)) = (real, homes_folder()) else {
        return Vec::new();
    };
    match env_in(p, &real, &homes) {
        Ok(env) => env,
        Err(e) => {
            eprintln!("odek: could not set up the home for {}: {e}", p.name);
            own_env(p, &real, None)
        }
    }
}

/// The variables for the profile named `name`, read from its file now.
pub fn env_named(name: &str) -> Vec<(OsString, OsString)> {
    let Some(dir) = profile::folder() else {
        return Vec::new();
    };
    profile::load_all(&dir)
        .0
        .into_iter()
        .find(|p| p.name.eq_ignore_ascii_case(name))
        .map(|p| env_for(&p))
        .unwrap_or_default()
}

fn env_in(p: &Profile, real: &Path, homes: &Path) -> io::Result<Vec<(OsString, OsString)>> {
    if !p.home.seclude {
        return Ok(own_env(p, real, None));
    }
    let home = homes.join(folder_name(&p.name));
    std::fs::create_dir_all(&home)?;
    let shared = SHARED
        .iter()
        .map(|s| s.to_string())
        .chain(p.home.share.iter().cloned())
        .filter(|s| !p.home.private.iter().any(|k| k == s));
    for rel in shared {
        link(real, &home, &rel)?;
    }
    // A private entry still linked from before: unlink it (links only).
    for rel in &p.home.private {
        let at = home.join(rel);
        if at.symlink_metadata().is_ok_and(|m| m.is_symlink())
            && std::fs::read_link(&at).is_ok_and(|to| to == real.join(rel))
        {
            std::fs::remove_file(&at)?;
        }
    }
    let mut env = vec![
        (OsString::from("HOME"), home.clone().into_os_string()),
        (OsString::from("ODEK_REAL_HOME"), real.as_os_str().to_owned()),
    ];
    // Claude Code shared with the real home runs there itself (see
    // `claude_shim`), so its config and sessions keep one path.
    let private = |k: &str| p.home.private.iter().any(|s| s == k);
    if !private(".claude") && !private(".claude.json") {
        let all = profile::folder()
            .map(|d| profile::load_all(&d).0)
            .unwrap_or_default();
        let shim = claude_shim(real, homes, &all)?;
        if let Some(z) = std::env::var_os("ZDOTDIR") {
            env.push(("ODEK_ZDOTDIR".into(), z));
        }
        env.push(("ZDOTDIR".into(), shim.into_os_string()));
    }
    // XDG folders set to somewhere under the real home move with it.
    for key in [
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
    ] {
        if let Some(rest) = std::env::var_os(key)
            .and_then(|v| PathBuf::from(v).strip_prefix(real).ok().map(Path::to_path_buf))
        {
            env.push((key.into(), home.join(rest).into_os_string()));
        }
    }
    env.extend(own_env(p, real, Some(&home)));
    Ok(env)
}

/// The profile's name and `[env]`, with `~/` as the home its shells get.
fn own_env(p: &Profile, real: &Path, home: Option<&Path>) -> Vec<(OsString, OsString)> {
    let home = home.unwrap_or(real);
    let mut env = vec![(OsString::from("ODEK_PROFILE"), OsString::from(&p.name))];
    for (k, v) in &p.home.env {
        let v = match v.strip_prefix("~/") {
            Some(rest) => home.join(rest).into_os_string(),
            None if v == "~" => home.as_os_str().to_owned(),
            None => v.into(),
        };
        env.push((k.into(), v));
    }
    env
}

/// A zsh startup folder (`ZDOTDIR`) that puts the user's own back, then
/// wraps `claude` so it runs with the real HOME. Claude Code keeps its config
/// and sessions under home; seeing them through a profile's home gives them a
/// second path, and sessions saved under one fail to open from the other.
/// Its Bash commands still get the profile's home (via `CLAUDE_ENV_FILE`), so
/// logins such as railway and aws stay with the profile there too.
fn claude_shim(real: &Path, homes: &Path, all: &[Profile]) -> io::Result<PathBuf> {
    let dir = homes.join(".zsh");
    std::fs::create_dir_all(&dir)?;
    let env_file = dir.join("claude-env.sh");
    let zshenv = format!(
        r#"# Written by odek for secluded profiles; it is rewritten at each start.
# Put the user's ZDOTDIR back so the rest of zsh's startup is theirs.
if [[ -n "$ODEK_ZDOTDIR" ]]; then ZDOTDIR="$ODEK_ZDOTDIR"; else unset ZDOTDIR; fi
unset ODEK_ZDOTDIR
[[ -r "${{ZDOTDIR:-$HOME}}/.zshenv" ]] && source "${{ZDOTDIR:-$HOME}}/.zshenv"
# Claude Code runs with the real home; its commands get the profile's back.
if [[ -n "$ODEK_REAL_HOME" && "$HOME" != "$ODEK_REAL_HOME" ]]; then
  claude() {{
    ODEK_GROUP_HOME="$HOME" CLAUDE_ENV_FILE={env} HOME="$ODEK_REAL_HOME" command claude "$@"
  }}
fi
"#,
        env = profile::command_line(&[env_file.to_string_lossy().into_owned()]),
    );
    write_if_changed(&dir.join(".zshenv"), &zshenv)?;
    write_if_changed(&env_file, &env_script(real, homes, all))?;
    Ok(dir)
}

/// `claude-env.sh`: the home for Claude Code's Bash commands. Background
/// sessions all run under one Claude daemon, which keeps the environment of
/// whichever group's `claude` started it, so `$ODEK_GROUP_HOME` can name
/// another group's home. The folder the command runs in decides first: the
/// home of the profile whose pane folder holds it (the deepest one wins).
/// Only outside every profile's folders does the inherited home count.
fn env_script(real: &Path, homes: &Path, all: &[Profile]) -> String {
    let mut by_dir: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut clash: Vec<PathBuf> = Vec::new();
    for p in all {
        let private = |k: &str| p.home.private.iter().any(|s| s == k);
        if private(".claude") || private(".claude.json") {
            continue; // its Claude Code runs in its own home, not through here
        }
        let home = if p.home.seclude {
            homes.join(folder_name(&p.name))
        } else {
            real.to_path_buf()
        };
        for tab in &p.tabs {
            for dir in pane_dirs(&tab.layout) {
                let dir = expand_in(real, dir);
                // Home itself (or /) holds everything: no clue to a profile.
                if dir == real || dir.parent().is_none() || !dir.is_absolute() {
                    continue;
                }
                match by_dir.iter().find(|(d, _)| *d == dir) {
                    Some((_, h)) if *h != home => clash.push(dir),
                    Some(_) => {}
                    None => by_dir.push((dir, home.clone())),
                }
            }
        }
    }
    // A folder two profiles both open says nothing either way.
    by_dir.retain(|(d, _)| !clash.contains(d));
    // Deepest first, so a profile on a subfolder beats one on its parent.
    by_dir.sort_by(|a, b| {
        let depth = |p: &Path| p.components().count();
        depth(&b.0).cmp(&depth(&a.0)).then_with(|| a.0.cmp(&b.0))
    });
    let mut out = String::from(
        "# Written by odek: run before each of Claude Code's Bash commands.\n\
         # The folder picks the profile's home; the inherited one is the fallback.\n\
         case \"$PWD/\" in\n",
    );
    for (dir, home) in &by_dir {
        // The folder as written and, through any symlink, as `pwd` may say it.
        let mut forms = vec![dir.clone()];
        if let Ok(c) = std::fs::canonicalize(dir)
            && c != *dir
        {
            forms.push(c);
        }
        let patterns: Vec<String> = forms
            .iter()
            .map(|d| format!("{}*", profile::command_line(&[format!("{}/", d.display())])))
            .collect();
        let home = home.to_string_lossy().into_owned();
        out.push_str(&format!(
            "  {}) export HOME={} ;;\n",
            patterns.join("|"),
            profile::command_line(&[home]),
        ));
    }
    out.push_str("  *) [ -n \"$ODEK_GROUP_HOME\" ] && export HOME=\"$ODEK_GROUP_HOME\" ;;\nesac\n");
    out
}

/// Every pane's folder in a tab, as written.
fn pane_dirs(l: &profile::Layout) -> Vec<&str> {
    match l {
        profile::Layout::Pane { dir, .. } => vec![dir.as_str()],
        profile::Layout::Split { first, second, .. } => {
            let mut v = pane_dirs(first);
            v.extend(pane_dirs(second));
            v
        }
    }
}

/// `~` and `~/…` against the real home, trailing slashes dropped.
fn expand_in(real: &Path, dir: &str) -> PathBuf {
    let dir = dir.trim();
    let p = match dir {
        "" | "~" => real.to_path_buf(),
        _ => match dir.strip_prefix("~/") {
            Some(rest) => real.join(rest),
            None => PathBuf::from(dir),
        },
    };
    p.components().collect()
}

fn write_if_changed(path: &Path, text: &str) -> io::Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|t| t == text) {
        return Ok(());
    }
    std::fs::write(path, text)
}

/// Link `rel` in `home` to the real one, if that exists and `home` has
/// nothing there yet.
fn link(real: &Path, home: &Path, rel: &str) -> io::Result<()> {
    let from = real.join(rel);
    let at = home.join(rel);
    if from.symlink_metadata().is_err() || at.symlink_metadata().is_ok() {
        return Ok(());
    }
    if let Some(parent) = at.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::os::unix::fs::symlink(&from, &at)
}

/// A profile's name as a folder name.
fn folder_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c == '/' || c == ':' || c.is_control() {
                '-'
            } else {
                c
            }
        })
        .collect();
    let s = s.trim().trim_start_matches('.');
    if s.is_empty() { "profile".into() } else { s.into() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::profile::Home;

    fn profile(home: Home) -> Profile {
        Profile {
            name: "Work".into(),
            open_at_launch: false,
            tabs: Vec::new(),
            home,
        }
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("odek-seclude-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn get<'a>(env: &'a [(OsString, OsString)], key: &str) -> Option<&'a OsString> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    #[test]
    fn gives_a_home_of_its_own_with_shared_things_linked() {
        let root = tmp("home");
        let real = root.join("real");
        std::fs::create_dir_all(real.join(".ssh")).unwrap();
        std::fs::create_dir_all(real.join(".aws")).unwrap();
        std::fs::create_dir_all(real.join(".railway")).unwrap();
        std::fs::write(real.join(".zshrc"), "").unwrap();
        std::fs::write(real.join(".claude.json"), "").unwrap();
        let p = profile(Home {
            share: vec![".aws".into()],
            private: vec![".claude.json".into()],
            env: vec![("KUBECONFIG".into(), "~/.kube/work".into())],
            ..Home::default()
        });
        let env = env_in(&p, &real, &root.join("homes")).unwrap();
        let home = root.join("homes/Work");
        assert_eq!(get(&env, "HOME"), Some(&home.clone().into_os_string()));
        assert_eq!(get(&env, "ODEK_REAL_HOME"), Some(&real.clone().into_os_string()));
        assert_eq!(get(&env, "ODEK_PROFILE"), Some(&"Work".into()));
        assert_eq!(
            get(&env, "KUBECONFIG"),
            Some(&home.join(".kube/work").into_os_string())
        );
        for shared in [".zshrc", ".ssh", ".aws"] {
            assert_eq!(std::fs::read_link(home.join(shared)).unwrap(), real.join(shared));
        }
        // Logins and anything not listed stay apart.
        assert!(home.join(".railway").symlink_metadata().is_err());
        assert!(home.join(".claude.json").symlink_metadata().is_err());

        // A profile's own file is never replaced by a link…
        std::fs::remove_file(home.join(".zshrc")).unwrap();
        std::fs::write(home.join(".zshrc"), "mine").unwrap();
        // …and making something private later unlinks it.
        let p = profile(Home {
            private: vec![".ssh".into()],
            ..Home::default()
        });
        env_in(&p, &real, &root.join("homes")).unwrap();
        assert_eq!(std::fs::read_to_string(home.join(".zshrc")).unwrap(), "mine");
        assert!(home.join(".ssh").symlink_metadata().is_err());
        assert!(real.join(".ssh").is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn claude_runs_in_the_real_home() {
        let root = tmp("claude");
        let homes = root.join("homes");
        let env = env_in(&profile(Home::default()), &root, &homes).unwrap();
        let shim = homes.join(".zsh");
        assert_eq!(get(&env, "ZDOTDIR"), Some(&shim.clone().into_os_string()));
        let zshenv = std::fs::read_to_string(shim.join(".zshenv")).unwrap();
        assert!(zshenv.contains("HOME=\"$ODEK_REAL_HOME\" command claude \"$@\""));
        assert!(zshenv.contains(&shim.join("claude-env.sh").to_string_lossy().into_owned()));
        let env_file = std::fs::read_to_string(shim.join("claude-env.sh")).unwrap();
        assert!(env_file.contains("export HOME=\"$ODEK_GROUP_HOME\""));
        assert!(env_file.contains("case \"$PWD/\" in"));
        // A profile keeping Claude Code apart keeps its own home for it.
        let p = profile(Home {
            private: vec![".claude".into()],
            ..Home::default()
        });
        assert_eq!(get(&env_in(&p, &root, &homes).unwrap(), "ZDOTDIR"), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn with_dirs(name: &str, dirs: &[&str], home: Home) -> Profile {
        let pane = |d: &str| profile::Layout::Pane {
            dir: d.into(),
            run: None,
            focused: false,
        };
        let tabs = dirs
            .iter()
            .map(|d| profile::ProfileTab {
                name: None,
                layout: pane(d),
            })
            .collect();
        Profile {
            name: name.into(),
            open_at_launch: false,
            tabs,
            home,
        }
    }

    /// HOME after sourcing `script` in `pwd` with `group` inherited.
    fn home_after(script: &str, pwd: &Path, group: &str) -> String {
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("{script}\nprintf %s \"$HOME\""))
            .current_dir(pwd)
            .env("HOME", "/inherited-real")
            .env("ODEK_GROUP_HOME", group)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    }

    #[test]
    fn the_folder_picks_the_home_not_the_daemon() {
        let root = tmp("byfolder");
        let real = root.join("real");
        let homes = root.join("homes");
        for d in [
            "Developer/personal/odek",
            "Developer/aiconec",
            "Developer/both",
            "notes",
        ] {
            std::fs::create_dir_all(real.join(d)).unwrap();
        }
        let all = [
            with_dirs(
                "Personal",
                &["~/Developer/personal", "~", "~/Developer/both"],
                Home::default(),
            ),
            with_dirs(
                "Aiconec",
                &["~/Developer/aiconec/", "~/Developer/both"],
                Home::default(),
            ),
            with_dirs(
                "Odek",
                &["~/Developer/personal/odek"],
                Home {
                    seclude: false,
                    ..Home::default()
                },
            ),
            with_dirs(
                "Apart",
                &["~/notes"],
                Home {
                    private: vec![".claude".into()],
                    ..Home::default()
                },
            ),
        ];
        let script = env_script(&real, &homes, &all);
        let aiconec = homes.join("Aiconec").display().to_string();
        let personal = homes.join("Personal").display().to_string();
        // A session started by an Aiconec daemon, working in a Personal folder.
        assert_eq!(
            home_after(&script, &real.join("Developer/personal"), &aiconec),
            personal
        );
        assert_eq!(
            home_after(&script, &real.join("Developer/aiconec"), &personal),
            aiconec
        );
        // The deepest folder wins: a non-secluded profile gets the real home.
        assert_eq!(
            home_after(&script, &real.join("Developer/personal/odek"), &aiconec),
            real.display().to_string()
        );
        // Home itself, a folder two profiles share, and a profile keeping
        // Claude Code apart all leave the inherited home.
        for d in ["", "Developer/both", "notes"] {
            assert_eq!(home_after(&script, &real.join(d), &aiconec), aiconec);
        }
        // Nothing inherited and no profile folder: HOME stays as it was.
        assert_eq!(home_after(&script, &real.join("notes"), ""), "/inherited-real");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn not_secluded_keeps_the_real_home() {
        let root = tmp("off");
        let p = profile(Home {
            seclude: false,
            env: vec![("A".into(), "~".into())],
            ..Home::default()
        });
        let env = env_in(&p, &root, &root.join("homes")).unwrap();
        assert_eq!(get(&env, "HOME"), None);
        assert_eq!(get(&env, "A"), Some(&root.clone().into_os_string()));
        assert!(!root.join("homes").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn folder_names() {
        assert_eq!(folder_name("Work: client/a"), "Work- client-a");
        assert_eq!(folder_name("..."), "profile");
    }
}
