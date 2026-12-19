use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use maki_storage::{StateDir, atomic_write, auth, blocking, paths};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{McpSkillDef, McpSkillInfo, ServerConfig, Transport};

const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_BYTES: u64 = 2 * 1024 * 1024;

pub(super) struct SkillCache {
    path: PathBuf,
    scope: [u8; 32],
}

#[derive(Deserialize, Serialize)]
struct Catalogue {
    scope: [u8; 32],
    skills: Vec<Shortcut>,
}

#[derive(Deserialize, Serialize)]
struct Shortcut {
    name: String,
    description: String,
    uri: String,
}

impl SkillCache {
    pub(super) fn for_server(config: &ServerConfig, origin: &Path) -> Option<Self> {
        let Transport::Http {
            url,
            headers,
            ca_file,
            ..
        } = &config.transport
        else {
            return None;
        };
        if !config.skills || origin.as_os_str().is_empty() {
            return None;
        }
        let server = &config.name;
        let auth = auth::load_mcp_auth(&StateDir::resolve().ok()?, server, url);
        let identity = auth.and_then(|data| {
            data.tokens
                .map(|t| (data.client_id, t.account_id.unwrap_or(t.access)))
        });
        let headers: BTreeMap<_, _> = headers.iter().collect();
        let scope = serde_json::to_vec(&(origin, server, url, ca_file, headers, identity)).ok()?;
        let key: String = Sha256::digest(serde_json::to_vec(&(origin, server)).ok()?)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Some(Self {
            path: paths::cache_dir()
                .ok()?
                .join(format!("mcp-skills-{key}.json")),
            scope: Sha256::digest(scope).into(),
        })
    }

    pub(super) fn read(&self, server: &str) -> Option<Vec<McpSkillInfo>> {
        let meta = fs::metadata(&self.path).ok()?;
        if meta.len() > MAX_BYTES || meta.modified().ok()?.elapsed().ok()? > MAX_AGE {
            return None;
        }
        let cache: Catalogue = serde_json::from_slice(&fs::read(&self.path).ok()?).ok()?;
        if self.scope != cache.scope {
            return None;
        }
        Some(
            cache
                .skills
                .into_iter()
                .map(|skill| McpSkillInfo {
                    server: server.to_owned(),
                    name: skill.name,
                    description: skill.description,
                    uri: skill.uri,
                    files: Vec::new(),
                    dynamic: false,
                })
                .collect(),
        )
    }

    pub(super) async fn save(self, skills: &[McpSkillDef]) {
        let skills = skills
            .iter()
            .map(|skill| Shortcut {
                name: skill.name.clone(),
                description: skill.description.clone(),
                uri: skill.uri.clone(),
            })
            .collect();
        let catalogue = Catalogue {
            scope: self.scope,
            skills,
        };
        blocking(move || {
            if let Ok(data) = serde_json::to_vec(&catalogue)
                && data.len() as u64 <= MAX_BYTES
            {
                let _ = atomic_write(&self.path, &data);
            }
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use rmcp::model::SkillResources;
    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    async fn shortcuts_expire_and_never_cross_servers_or_credentials() {
        let dir = tempdir().unwrap();
        let origin = dir.path().join("mcp.toml");
        let server = |url: &str, auth: &str| ServerConfig {
            name: "hub".into(),
            skills: true,
            always_load: false,
            timeout: Duration::from_secs(1),
            startup_timeout: Duration::from_secs(1),
            transport: Transport::Http {
                url: url.into(),
                headers: [("Authorization".into(), auth.into())].into(),
                oauth: None,
                ca_file: None,
            },
        };
        let path = dir.path().join("skills.json");
        let cache = |config: &ServerConfig| {
            let mut cache = SkillCache::for_server(config, &origin).unwrap();
            cache.path = path.clone();
            cache
        };
        let first = server("https://one.example", "first-credential");
        let skill = McpSkillDef {
            server: first.name.clone(),
            name: "orchestrate".into(),
            description: "Coordinate".into(),
            uri: "skill://hub/orchestrate/SKILL.md".into(),
            resources: SkillResources::Dynamic,
        };
        cache(&first).save(&[skill]).await;
        let saved = fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("first-credential"));
        assert!(!saved.contains("resources"));
        let read = |config: &ServerConfig| cache(config).read(&config.name);
        assert_eq!(read(&first).unwrap()[0].name, "orchestrate");
        assert!(read(&server("https://two.example", "first-credential")).is_none());
        assert!(read(&server("https://one.example", "changed")).is_none());
        fs::File::open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - MAX_AGE)
            .unwrap();
        assert!(read(&first).is_none());
        fs::write(&path, "broken json").unwrap();
        assert!(read(&first).is_none());
        let disabled = ServerConfig {
            skills: false,
            ..first
        };
        assert!(SkillCache::for_server(&disabled, &origin).is_none());
    }
}
