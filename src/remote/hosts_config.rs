use crate::remote::Host;
use crate::remote::ssh_config::{SshHostEntry, parse_ssh_config};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Every host ARX can open: `~/.config/arx/hosts.toml` first, then the aliases
/// from `~/.ssh/config`. The second value describes a file that was skipped.
pub fn load_hosts() -> (Vec<Host>, Option<String>) {
    let mut problems = Vec::new();
    let ssh = parse_ssh_config().unwrap_or_else(|error| {
        problems.push(error.to_string());
        BTreeMap::new()
    });
    let path = hosts_path();
    let bookmarks = match std::fs::read_to_string(&path) {
        Ok(content) => toml::from_str::<HostsFile>(&content)
            .map(|file| file.hosts)
            .unwrap_or_else(|error| {
                problems.push(format!("bad hosts.toml: {}", error.message()));
                Vec::new()
            }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            problems.push(format!("{}: {error}", path.display()));
            Vec::new()
        }
    };
    let problem = (!problems.is_empty()).then(|| problems.join("; "));
    (merge_hosts(bookmarks, &ssh), problem)
}

fn merge_hosts(bookmarks: Vec<HostToml>, ssh: &BTreeMap<String, SshHostEntry>) -> Vec<Host> {
    let mut hosts: Vec<Host> = bookmarks
        .into_iter()
        .map(|bookmark| {
            // Without an ssh alias to go by, connect to the given address.
            // shortcut: user@host cannot carry a port; such hosts need an ssh alias.
            let direct = (bookmark.ssh_alias.is_none()
                && bookmark.port == default_port()
                && !ssh.contains_key(&bookmark.id))
            .then(|| match &bookmark.user {
                Some(user) => format!("{user}@{}", bookmark.hostname),
                None => bookmark.hostname.clone(),
            });
            let mut host = Host::from(bookmark);
            if let Some(direct) = direct {
                host.ssh_alias = direct;
            }
            host
        })
        .collect();
    for (alias, entry) in ssh {
        if hosts.iter().any(|host| host.ssh_alias == *alias) {
            continue;
        }
        let mut host = Host::from_alias(alias);
        if let Some(hostname) = &entry.hostname {
            host.hostname.clone_from(hostname);
        }
        if let Some(user) = &entry.user {
            host.user.clone_from(user);
        }
        host.port = entry.port.unwrap_or(host.port);
        hosts.push(host);
    }
    hosts
}

fn hosts_path() -> PathBuf {
    dirs::config_dir()
        .map(|d| d.join("arx").join("hosts.toml"))
        .unwrap_or_else(|| PathBuf::from("hosts.toml"))
}

#[derive(serde::Deserialize)]
struct HostsFile {
    #[serde(default)]
    hosts: Vec<HostToml>,
}

#[derive(serde::Deserialize)]
struct HostToml {
    id: String,
    name: String,
    #[serde(default)]
    ssh_alias: Option<String>,
    hostname: String,
    #[serde(default = "default_port")]
    port: u16,
    user: Option<String>,
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    favorite: bool,
    default_path: Option<String>,
    #[serde(default)]
    transfer_preference: Option<String>,
    notes: Option<String>,
}

fn default_port() -> u16 {
    22
}
fn default_user() -> String {
    std::env::var("USER").unwrap_or_else(|_| "root".into())
}

impl From<HostToml> for Host {
    fn from(h: HostToml) -> Self {
        let ssh_alias = h.ssh_alias.unwrap_or_else(|| h.id.clone());
        let transfer_preference = match h.transfer_preference.as_deref() {
            Some("rsync") => crate::remote::TransferPreference::Rsync,
            Some("sftp") => crate::remote::TransferPreference::Sftp,
            _ => crate::remote::TransferPreference::Auto,
        };
        Self {
            id: h.id,
            name: h.name,
            ssh_alias,
            hostname: h.hostname,
            port: h.port,
            user: h.user.unwrap_or_else(default_user),
            group_ids: h.groups.into_iter().collect(),
            tags: h.tags.into_iter().collect(),
            favorite: h.favorite,
            default_path: h.default_path,
            transfer_preference,
            notes: h.notes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_host() {
        let toml = r#"
[[hosts]]
id = "nuc"
name = "Headless NUC"
hostname = "192.168.1.10"
"#;
        let hf: HostsFile = toml::from_str(toml).unwrap();
        assert_eq!(hf.hosts.len(), 1);
        let host: Host = hf.hosts.into_iter().next().unwrap().into();
        assert_eq!(host.id, "nuc");
        assert_eq!(host.hostname, "192.168.1.10");
        assert_eq!(host.port, 22);
    }

    #[test]
    fn list_merges_bookmarks_and_ssh_aliases() {
        let bookmarks: HostsFile = toml::from_str(
            r#"
[[hosts]]
id = "nuc"
name = "Headless NUC"
hostname = "192.168.1.10"
user = "aibo"

[[hosts]]
id = "db"
name = "Database"
ssh_alias = "Prod"
hostname = "ignored"
"#,
        )
        .unwrap();
        let ssh = BTreeMap::from([
            ("Prod".to_string(), SshHostEntry::default()),
            (
                "web".to_string(),
                SshHostEntry {
                    hostname: Some("10.0.0.2".into()),
                    port: Some(2222),
                    ..Default::default()
                },
            ),
        ]);
        let hosts = merge_hosts(bookmarks.hosts, &ssh);
        let aliases: Vec<_> = hosts.iter().map(|host| host.ssh_alias.as_str()).collect();
        // `nuc` is unknown to ssh, so it must be reached by address.
        assert_eq!(aliases, ["aibo@192.168.1.10", "Prod", "web"]);
        assert_eq!(hosts[1].name, "Database");
        assert_eq!(
            (hosts[2].hostname.as_str(), hosts[2].port),
            ("10.0.0.2", 2222)
        );
    }
}
