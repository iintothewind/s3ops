//! The part of OpenSSH's client config (`~/.ssh/config`) that s3ops needs: which hosts exist
//! (import) and how to reach one (host, port, user, keys, agent). First value wins, as in ssh;
//! `IdentityFile` accumulates. `Match` supports `all`, `host`, `originalhost` and `user`; a block
//! with any other criterion is ignored.

use std::path::{Path, PathBuf};

use globset::GlobBuilder;

const MAX_INCLUDE_DEPTH: usize = 16;
/// Tried when no `IdentityFile` is set.
const DEFAULT_KEYS: [&str; 3] = ["id_ed25519", "id_ecdsa", "id_rsa"];

/// How to reach one host alias.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Host {
    pub alias: String,
    pub hostname: String,
    pub port: u16,
    pub user: String,
    /// Existing or not, in the order to try them.
    pub identity_files: Vec<PathBuf>,
    /// Use only `identity_files`, not every key the agent holds.
    pub identities_only: bool,
    /// `IdentityAgent`: a socket path, `none` or `SSH_AUTH_SOCK`; `None` = the default agent.
    pub identity_agent: Option<String>,
    /// Name to look up in known_hosts instead of the host name.
    pub host_key_alias: Option<String>,
    /// The `ProxyJump` / `ProxyCommand` value; such hosts are not supported.
    pub proxy: Option<String>,
}

/// Aliases that can be connected to by name: `Host` patterns without wildcards, in file order.
pub fn hosts(ssh_dir: &Path) -> Vec<Host> {
    let mut aliases: Vec<String> = Vec::new();
    visit(&ssh_dir.join("config"), ssh_dir, 0, &mut |keyword, args| {
        if keyword == "host" {
            for a in args {
                if !a.contains(['*', '?', '!']) && !aliases.contains(a) {
                    aliases.push(a.clone());
                }
            }
        }
        true
    });
    aliases.iter().map(|a| resolve(ssh_dir, a)).collect()
}

/// Settings of `alias`. An alias no block mentions is a plain host name, as with ssh.
pub fn resolve(ssh_dir: &Path, alias: &str) -> Host {
    let home = ssh_dir.parent().unwrap_or(ssh_dir);
    let local_user = local_user();
    let mut s = Settings::default();
    let mut active = true;
    visit(&ssh_dir.join("config"), ssh_dir, 0, &mut |keyword, args| {
        match keyword {
            "host" => active = host_matches(args, alias),
            "match" => active = match_applies(args, alias, &s, &local_user),
            _ if active => s.set(keyword, args),
            _ => {}
        }
        active
    });

    let hostname = s.hostname.map_or_else(
        || alias.to_owned(),
        |h| expand(&h, |c| (c == 'h').then(|| alias.to_owned())),
    );
    let user = s.user.unwrap_or_else(|| local_user.clone());
    let port = s.port.unwrap_or(22);
    let expand_path = |text: &str| {
        let text = expand(text, |c| match c {
            'd' => Some(home.to_string_lossy().into_owned()),
            'h' => Some(hostname.clone()),
            'n' => Some(alias.to_owned()),
            'p' => Some(port.to_string()),
            'r' => Some(user.clone()),
            'u' => Some(local_user.clone()),
            _ => None,
        });
        expand_home(&text, home)
    };
    let identity_files = if s.identity_files.is_empty() {
        DEFAULT_KEYS.iter().map(|k| ssh_dir.join(k)).collect()
    } else {
        s.identity_files
            .iter()
            .filter(|f| !f.eq_ignore_ascii_case("none"))
            .map(|f| expand_path(f))
            .collect()
    };
    let identity_agent = s.identity_agent.map(|a| match a.as_str() {
        "none" | "SSH_AUTH_SOCK" => a,
        path => match path.strip_prefix('$') {
            Some(var) => std::env::var(var.trim_matches(['{', '}'])).unwrap_or_else(|_| "none".to_owned()),
            None => expand_path(path).to_string_lossy().into_owned(),
        },
    });
    Host {
        alias: alias.to_owned(),
        port,
        identity_files,
        identities_only: s.identities_only.unwrap_or(false),
        identity_agent,
        host_key_alias: s.host_key_alias,
        proxy: s.proxy.filter(|p| !p.eq_ignore_ascii_case("none")),
        hostname,
        user,
    }
}

/// `~` and `~/…` relative to `home`; relative paths are kept.
pub(super) fn expand_home(path: &str, home: &Path) -> PathBuf {
    match path.strip_prefix('~') {
        Some("") => home.to_path_buf(),
        Some(rest) if rest.starts_with(['/', '\\']) => home.join(&rest[1..]),
        _ => PathBuf::from(path),
    }
}

fn local_user() -> String {
    ["USER", "LOGNAME", "USERNAME"]
        .iter()
        .find_map(|v| std::env::var(v).ok().filter(|u| !u.is_empty()))
        .unwrap_or_default()
}

#[derive(Default)]
struct Settings {
    hostname: Option<String>,
    port: Option<u16>,
    user: Option<String>,
    identity_files: Vec<String>,
    identities_only: Option<bool>,
    identity_agent: Option<String>,
    host_key_alias: Option<String>,
    proxy: Option<String>,
}

impl Settings {
    fn set(&mut self, keyword: &str, args: &[String]) {
        let Some(first) = args.first() else { return };
        let text = |slot: &mut Option<String>| {
            slot.get_or_insert_with(|| first.clone());
        };
        match keyword {
            "hostname" => text(&mut self.hostname),
            "user" => text(&mut self.user),
            "identityagent" => text(&mut self.identity_agent),
            "hostkeyalias" => text(&mut self.host_key_alias),
            // Whichever comes first applies, including `none`.
            "proxyjump" | "proxycommand" => text(&mut self.proxy),
            "port" => self.port = self.port.or(first.parse().ok()),
            "identitiesonly" => {
                self.identities_only.get_or_insert(first.eq_ignore_ascii_case("yes"));
            }
            "identityfile" if !self.identity_files.contains(first) => self.identity_files.push(first.clone()),
            _ => {}
        }
    }
}

/// `*`/`?` patterns; a matching `!pattern` rejects the host whatever else matches.
fn host_matches(patterns: &[String], name: &str) -> bool {
    let mut matched = false;
    for p in patterns {
        let (negated, p) = p.strip_prefix('!').map_or((false, p.as_str()), |p| (true, p));
        if wildcard(p, name) {
            if negated {
                return false;
            }
            matched = true;
        }
    }
    matched
}

fn match_applies(args: &[String], alias: &str, s: &Settings, local_user: &str) -> bool {
    let mut args = args.iter();
    let mut any = false;
    while let Some(criterion) = args.next() {
        any = true;
        let value = match criterion.to_ascii_lowercase().as_str() {
            "all" => continue,
            "host" => s.hostname.as_deref().unwrap_or(alias),
            "originalhost" => alias,
            "user" => s.user.as_deref().unwrap_or(local_user),
            _ => return false,
        };
        let Some(patterns) = args.next() else { return false };
        let patterns: Vec<String> = patterns.split(',').map(str::to_owned).collect();
        if !host_matches(&patterns, value) {
            return false;
        }
    }
    any
}

/// `*` and `?` only; every other character is literal.
fn wildcard(pattern: &str, name: &str) -> bool {
    let (p, n): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    let (mut i, mut j, mut star) = (0, 0, None);
    while j < n.len() {
        if i < p.len() && p[i] == '*' {
            star = Some((i, j));
            i += 1;
        } else if i < p.len() && (p[i] == '?' || p[i] == n[j]) {
            i += 1;
            j += 1;
        } else if let Some((si, sj)) = star {
            i = si + 1;
            j = sj + 1;
            star = Some((si, sj + 1));
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == '*')
}

/// Replaces `%x` tokens; `%%` is a percent sign, unknown tokens stay as they are.
fn expand(text: &str, token: impl Fn(char) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('%') => out.push('%'),
            Some(t) => match token(t) {
                Some(value) => out.push_str(&value),
                None => out.extend(['%', t]),
            },
            None => out.push('%'),
        }
    }
    out
}

/// Calls `on(keyword, args)` for every line of `file` and its includes. The return value says
/// whether the current block applies; an `Include` in a block that does not is skipped, and a
/// block opened inside an included file ends with that file.
fn visit(file: &Path, ssh_dir: &Path, depth: usize, on: &mut dyn FnMut(&str, &[String]) -> bool) {
    let Ok(text) = std::fs::read(file) else { return };
    let text = String::from_utf8_lossy(&text);
    // The block header in force, replayed after an include that may have opened others.
    let mut block: Option<(String, Vec<String>)> = None;
    let mut applies = true;
    for line in text.lines() {
        let Some((keyword, args)) = split_line(line) else {
            continue;
        };
        if keyword != "include" {
            applies = on(&keyword, &args);
            if keyword == "host" || keyword == "match" {
                block = Some((keyword, args));
            }
            continue;
        }
        if !applies || depth >= MAX_INCLUDE_DEPTH {
            continue;
        }
        for pattern in &args {
            let home = ssh_dir.parent().unwrap_or(ssh_dir);
            let path = expand_home(pattern, home);
            let path = if path.is_absolute() { path } else { ssh_dir.join(path) };
            for included in glob_paths(&path) {
                visit(&included, ssh_dir, depth + 1, on);
                applies = match &block {
                    Some((keyword, args)) => on(keyword, args),
                    None => on("match", &["all".to_owned()]),
                };
            }
        }
    }
}

/// `Keyword value…` or `Keyword=value`, double quotes group; `None` for blanks and comments.
fn split_line(line: &str) -> Option<(String, Vec<String>)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let end = line.find(|c: char| c.is_whitespace() || c == '=').unwrap_or(line.len());
    let keyword = line[..end].to_ascii_lowercase();
    let rest = line[end..].trim_start();
    let rest = rest.strip_prefix('=').unwrap_or(rest);
    let mut args = Vec::new();
    let (mut current, mut quoted, mut started) = (String::new(), false, false);
    for c in rest.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if std::mem::take(&mut started) {
                    args.push(std::mem::take(&mut current));
                }
            }
            '#' if !quoted && !started => break,
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        args.push(current);
    }
    Some((keyword, args))
}

/// Files matching a path whose components may contain wildcards, sorted.
fn glob_paths(pattern: &Path) -> Vec<PathBuf> {
    let mut found = vec![PathBuf::new()];
    for component in pattern.components() {
        let part = component.as_os_str();
        let text = part.to_string_lossy();
        if !text.contains(['*', '?', '[']) {
            for p in &mut found {
                p.push(part);
            }
            continue;
        }
        let Ok(glob) = GlobBuilder::new(&text).literal_separator(true).build() else {
            return Vec::new();
        };
        let glob = glob.compile_matcher();
        found = found
            .iter()
            .filter_map(|dir| std::fs::read_dir(dir).ok())
            .flat_map(|entries| entries.flatten())
            .filter(|e| {
                let name = e.file_name();
                let hidden = name.to_string_lossy().starts_with('.') && !text.starts_with('.');
                !hidden && glob.is_match(&name)
            })
            .map(|e| e.path())
            .collect();
        found.sort();
    }
    found.retain(|p| p.is_file());
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let ssh = home.path().join(".ssh");
        for (name, text) in files {
            let path = ssh.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        (home, ssh)
    }

    #[test]
    fn first_value_wins_and_identity_files_accumulate() {
        let (home, ssh) = config(&[(
            "config",
            "# comment\nHost web\n  HostName=web.example.com\n  Port 2222 # trailing\n  IdentityFile ~/.ssh/a\n\
             Host web db !other\n  Port 1\n  User \"deploy er\"\n  IdentityFile %d/keys/%r-%h\n\
             Host *\n  User nobody\n  IdentitiesOnly yes\n",
        )]);
        let h = resolve(&ssh, "web");
        assert_eq!(
            (h.hostname.as_str(), h.port, h.user.as_str()),
            ("web.example.com", 2222, "deploy er")
        );
        assert_eq!(
            h.identity_files,
            [ssh.join("a"), home.path().join("keys/deploy er-web.example.com")]
        );
        assert!(h.identities_only);

        let h = resolve(&ssh, "unlisted");
        assert_eq!(
            (h.hostname.as_str(), h.port, h.user.as_str()),
            ("unlisted", 22, "nobody")
        );
        assert_eq!(h.identity_files[0], ssh.join("id_ed25519"));
    }

    #[test]
    fn lists_connectable_aliases_with_proxies_marked() {
        let (_home, ssh) = config(&[
            (
                "config",
                "Include conf.d/*.conf\nHost a b* c\n  ProxyJump bastion\nHost !x y\n  ProxyJump none\n",
            ),
            ("conf.d/1.conf", "Host inc\n  HostName 10.0.0.1\n"),
            ("conf.d/skip.txt", "Host no\n"),
        ]);
        let found = hosts(&ssh);
        let names: Vec<&str> = found.iter().map(|h| h.alias.as_str()).collect();
        assert_eq!(names, ["inc", "a", "c", "y"]);
        assert_eq!(found[0].hostname, "10.0.0.1");
        assert_eq!(found[1].proxy.as_deref(), Some("bastion"));
        assert_eq!(found[3].proxy, None);
    }

    #[test]
    fn includes_belong_to_their_block_and_do_not_leak() {
        let (_home, ssh) = config(&[
            (
                "config",
                "Host one\n  Include extra\n  Port 11\nHost two\n  Port 22\nInclude tail\n",
            ),
            ("extra", "User inner\nHost nested\n  Port 99\n"),
            ("tail", "User tail\n"),
        ]);
        let one = resolve(&ssh, "one");
        assert_eq!((one.user.as_str(), one.port), ("inner", 11));
        let two = resolve(&ssh, "two");
        assert_eq!((two.user.as_str(), two.port), ("tail", 22));
        assert_ne!(resolve(&ssh, "nested").port, 99);
    }

    #[test]
    fn match_blocks() {
        let (_home, ssh) = config(&[(
            "config",
            "Host w\n  HostName w.example.com\nMatch host *.example.com\n  User m\n\
             Match exec \"true\"\n  Port 5\nMatch all\n  Port 7\n",
        )]);
        let h = resolve(&ssh, "w");
        assert_eq!((h.user.as_str(), h.port), ("m", 7));
    }

    #[test]
    fn missing_config_and_wildcards() {
        let dir = tempfile::tempdir().unwrap();
        assert!(hosts(dir.path()).is_empty());
        assert!(wildcard("a*c?", "abbcd") && wildcard("*", "") && !wildcard("a?", "a") && !wildcard("a.c", "abc"));
    }
}
