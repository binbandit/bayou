use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use serde::de::DeserializeOwned;

use crate::error::{BayouError, Result};
use crate::model::{
    DEFAULT_IMAGE_SIZE, DEFAULT_MAX_SPARE_WORKSPACES, DEFAULT_MAX_SYNC_DEPTH, DEFAULT_PORT_BASE,
    DEFAULT_PORT_STRIDE, DEFAULT_SPARE_WORKSPACES, EffectiveRepoConfig, GlobalConfig, RepoConfig,
    SlotEnv,
};

fn load_config<T: Default + DeserializeOwned>(path: &Path) -> Result<T> {
    let config_error =
        |error: &dyn std::fmt::Display| BayouError::Config(format!("{}: {error}", path.display()));
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(T::default()),
        Err(error) => return Err(config_error(&error)),
    };
    toml::from_str(&contents).map_err(|error| config_error(&error))
}

pub fn load_global_config(path: &Path) -> Result<GlobalConfig> {
    load_config(path)
}

pub fn load_repo_file_config(repo_root: &Path) -> Result<RepoConfig> {
    load_config(&repo_root.join(".bayou.toml"))
}

pub fn resolve_effective_config(
    global_config_path: &Path,
    repo_name: &str,
    host_path: &Path,
) -> Result<EffectiveRepoConfig> {
    let mut global = load_global_config(global_config_path)?;
    let local = load_repo_file_config(host_path)?;
    let mut config = EffectiveRepoConfig {
        warm_cmd: None,
        base_branch: None,
        remote: "origin".into(),
        image_size: DEFAULT_IMAGE_SIZE.into(),
        max_sync_depth: DEFAULT_MAX_SYNC_DEPTH,
        spare_workspaces: DEFAULT_SPARE_WORKSPACES,
        max_spare_workspaces: global
            .max_spare_workspaces
            .unwrap_or(DEFAULT_MAX_SPARE_WORKSPACES),
        port_base: DEFAULT_PORT_BASE,
        port_stride: DEFAULT_PORT_STRIDE,
        env: Default::default(),
        exclude_seed_paths: Vec::new(),
    };
    let mut seen_paths = HashSet::new();
    for layer in [
        Some(global.defaults),
        Some(local),
        global.repos.remove(repo_name),
    ]
    .into_iter()
    .flatten()
    {
        config.warm_cmd = layer.warm_cmd.or(config.warm_cmd);
        config.base_branch = layer.base_branch.or(config.base_branch);
        config.remote = layer.remote.unwrap_or(config.remote);
        config.image_size = layer.image_size.unwrap_or(config.image_size);
        config.max_sync_depth = layer.max_sync_depth.unwrap_or(config.max_sync_depth);
        config.spare_workspaces = layer.spare_workspaces.unwrap_or(config.spare_workspaces);
        config.port_base = layer.port_base.unwrap_or(config.port_base);
        config.port_stride = layer.port_stride.unwrap_or(config.port_stride);
        config.env.extend(layer.env);
        for path in layer.exclude_seed_paths {
            if seen_paths.insert(path.clone()) {
                config.exclude_seed_paths.push(path);
            }
        }
    }
    config.spare_workspaces = config.spare_workspaces.min(config.max_spare_workspaces);
    for key in config.env.keys() {
        if !is_valid_shell_ident(key) {
            return Err(BayouError::Config(format!(
                "invalid environment variable name '{key}': must match [A-Za-z_][A-Za-z0-9_]*"
            )));
        }
    }
    Ok(config)
}

pub fn is_valid_shell_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn build_slot_env(
    cfg: &EffectiveRepoConfig,
    repo_name: &str,
    ws_id: &str,
    slot: u32,
    mount_point: &Path,
) -> SlotEnv {
    let slot_u16 = u16::try_from(slot).unwrap_or(u16::MAX);
    let port = cfg
        .port_base
        .checked_add(slot_u16.saturating_mul(cfg.port_stride))
        .unwrap_or_else(|| {
            // Wrap into the unprivileged ephemeral range (10000..60000) instead of collapsing at 65535.
            10000 + ((slot % 50_000) as u16)
        });
    let slot_text = slot.to_string();
    let port_text = port.to_string();
    let mount = mount_point.to_string_lossy();
    let mut vars = [
        ("BAYOU_SLOT".into(), slot_text.clone()),
        ("BAYOU_REPO".into(), repo_name.into()),
        ("BAYOU_WORKSPACE".into(), ws_id.into()),
        ("BAYOU_MOUNT".into(), mount.to_string()),
        ("BAYOU_PORT".into(), port_text.clone()),
    ]
    .into_iter()
    .collect::<std::collections::BTreeMap<_, _>>();
    let substitutions = [
        ("slot", slot_text.as_str()),
        ("port", port_text.as_str()),
        ("repo", repo_name),
        ("workspace", ws_id),
        ("mount", mount.as_ref()),
    ];
    for (key, value) in &cfg.env {
        vars.insert(key.clone(), interpolate(value, &substitutions));
    }
    SlotEnv { slot, port, vars }
}

fn interpolate(mut value: &str, substitutions: &[(&str, &str)]) -> String {
    let mut result = String::with_capacity(value.len());
    while let Some((prefix, rest)) = value.split_once("{{") {
        result.push_str(prefix);
        let Some((name, suffix)) = rest.split_once("}}") else {
            result.push_str("{{");
            result.push_str(rest);
            return result;
        };
        if let Some((_, replacement)) = substitutions.iter().find(|(key, _)| *key == name) {
            result.push_str(replacement);
            value = suffix;
        } else {
            result.push_str("{{");
            value = rest;
        }
    }
    result.push_str(value);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn resolve_effective_config_merges_with_global_repo_override_winning() {
        let tmp = TempDir::new().unwrap();
        let global_cfg = tmp.path().join("config.toml");
        let repo_dir = tmp.path().join("monorepo");
        fs::create_dir_all(&repo_dir).unwrap();

        fs::write(
            &global_cfg,
            r#"
[defaults]
image_size = "150g"
port_base = 4000
exclude_seed_paths = [".DS_Store"]

[defaults.env]
SHARED = "default"
PORT = "{{port}}"

[repos.monorepo]
warm_cmd = "pnpm install --frozen-lockfile"
port_stride = 20
exclude_seed_paths = [".DS_Store", "tmp"]

[repos.monorepo.env]
DB_URL = "postgres://localhost/app_{{slot}}"
"#,
        )
        .unwrap();

        fs::write(
            repo_dir.join(".bayou.toml"),
            r#"
warm_cmd = "npm ci"
base_branch = "develop"
exclude_seed_paths = ["coverage"]

[env]
SHARED = "repo-file"
"#,
        )
        .unwrap();

        let eff = resolve_effective_config(&global_cfg, "monorepo", &repo_dir).unwrap();
        assert_eq!(
            eff.warm_cmd.as_deref(),
            Some("pnpm install --frozen-lockfile")
        );
        assert_eq!(eff.base_branch.as_deref(), Some("develop"));
        assert_eq!(eff.image_size, "150g");
        assert_eq!(eff.port_base, 4000);
        assert_eq!(eff.port_stride, 20);
        assert_eq!(eff.exclude_seed_paths, vec![".DS_Store", "coverage", "tmp"]);

        let env = build_slot_env(&eff, "monorepo", "fix-1", 2, Path::new("/tmp/mnt/slot-2"));
        assert_eq!(env.port, 4040);
        assert_eq!(env.vars.get("BAYOU_SLOT").map(String::as_str), Some("2"));
        assert_eq!(env.vars.get("PORT").map(String::as_str), Some("4040"));
        assert_eq!(
            env.vars.get("DB_URL").map(String::as_str),
            Some("postgres://localhost/app_2")
        );
        assert_eq!(
            env.vars.get("SHARED").map(String::as_str),
            Some("repo-file")
        );
    }

    #[test]
    fn resolve_effective_config_rejects_invalid_shell_env_keys() {
        let tmp = TempDir::new().unwrap();
        let global_cfg = tmp.path().join("config.toml");
        let repo_dir = tmp.path().join("mono");
        fs::create_dir_all(&repo_dir).unwrap();
        fs::write(&global_cfg, "[defaults.env]\n\"BAD;KEY\" = \"1\"\n").unwrap();
        let err = resolve_effective_config(&global_cfg, "mono", &repo_dir).unwrap_err();
        assert!(matches!(err, BayouError::Config(_)));
    }
}
