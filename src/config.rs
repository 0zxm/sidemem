use std::{
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::chunking::{DEFAULT_CHUNK_TOKENS, DEFAULT_MAX_CHUNK_TOKENS, DEFAULT_OVERLAP_TOKENS};

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_EMBEDDING_MODEL: &str = "text-embedding-3-small";
const DEFAULT_CHAT_MODEL: &str = "gpt-4o-mini";
const DEFAULT_DB_FILENAME: &str = "sidemem.db";
const CONFIG_FILENAME: &str = "config.toml";

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ConfigFile {
    pub db_path: Option<String>,
    // Legacy shared OpenAI settings. Kept as fallback for existing config files.
    pub openai_api_key: Option<String>,
    pub openai_base_url: Option<String>,
    pub openai_embedding_model: Option<String>,
    pub openai_chat_model: Option<String>,
    pub embedding_api_key: Option<String>,
    pub embedding_base_url: Option<String>,
    pub embedding_model: Option<String>,
    /// Embedding 向量维度。不配置时由服务端返回模型默认维度。
    pub embedding_dimensions: Option<usize>,
    pub llm_api_key: Option<String>,
    pub llm_base_url: Option<String>,
    pub llm_model: Option<String>,
    pub chunk_tokens: Option<usize>,
    pub max_chunk_tokens: Option<usize>,
    pub overlap_tokens: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    #[allow(dead_code)]
    pub binary_dir: PathBuf,
    /// 实际使用的配置文件路径（不存在时为默认的同级 config.toml）。
    pub config_path: PathBuf,
    pub db_path: PathBuf,
    pub embedding_api_key: Option<String>,
    pub embedding_base_url: String,
    pub embedding_model: String,
    /// 请求的 Embedding 向量维度；`None` 表示不发送该参数，由服务端决定。
    pub embedding_dimensions: Option<usize>,

    pub llm_api_key: Option<String>,
    pub llm_base_url: String,
    pub llm_model: String,
    pub chunk_tokens: usize,
    pub max_chunk_tokens: usize,
    pub overlap_tokens: usize,
}

impl AppConfig {
    /// 加载配置。
    ///
    /// `cli_config` 为显式指定的配置文件路径（`--config` / `SIDEMEM_CONFIG`）；
    /// 为 `None` 时回退到二进制同级目录下的 `config.toml`。
    /// `cli_db` 为显式指定的数据库路径（`--db` / `SIDEMEM_DB`）。
    pub fn load(cli_db: Option<PathBuf>, cli_config: Option<PathBuf>) -> Result<Self> {
        let binary_dir = get_binary_dir()?;
        let config_explicit = cli_config.is_some();
        let (config_file_path, config_base_dir) = match cli_config {
            Some(path) => {
                let path = if path.is_absolute() {
                    path
                } else {
                    env::current_dir()?.join(path)
                };
                let base = path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| binary_dir.clone());
                (path, base)
            }
            None => (binary_dir.join(CONFIG_FILENAME), binary_dir.clone()),
        };

        // 显式指定的配置文件必须存在：路径写错时立刻报错，
        // 而不是静默退回默认值（否则看起来"配置生效了"却什么也没读到）。
        if config_explicit && !config_file_path.exists() {
            bail!("config file not found: {}", config_file_path.display());
        }

        let file_cfg = if config_file_path.exists() {
            let content = fs::read_to_string(&config_file_path).with_context(|| {
                format!(
                    "failed to read config file at {}",
                    config_file_path.display()
                )
            })?;
            toml::from_str::<ConfigFile>(&content).with_context(|| {
                format!(
                    "failed to parse config file at {}",
                    config_file_path.display()
                )
            })?
        } else {
            ConfigFile::default()
        };

        // Determine DB path: CLI arg > SIDEMEM_DB env > config.toml db_path > binary_dir/sidemem.db
        let db_path = if let Some(cli_db) = cli_db {
            cli_db
        } else if let Ok(env_db) = env::var("SIDEMEM_DB") {
            PathBuf::from(env_db)
        } else if let Some(cfg_db) = file_cfg.db_path.clone() {
            let p = Path::new(&cfg_db);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                // 相对路径按配置文件所在目录解析，便于把 config.toml 与 db 放在一起。
                config_base_dir.join(p)
            }
        } else {
            config_base_dir.join(DEFAULT_DB_FILENAME)
        };

        let resolved = resolve_connection_settings(&file_cfg, |key| env::var(key).ok())?;

        let chunk_tokens = file_cfg.chunk_tokens.unwrap_or(DEFAULT_CHUNK_TOKENS);
        let max_chunk_tokens = file_cfg
            .max_chunk_tokens
            .unwrap_or(DEFAULT_MAX_CHUNK_TOKENS)
            .max(chunk_tokens);
        let overlap_tokens = file_cfg.overlap_tokens.unwrap_or(DEFAULT_OVERLAP_TOKENS);

        Ok(Self {
            binary_dir,
            config_path: config_file_path,
            db_path,
            embedding_api_key: resolved.embedding_api_key,
            embedding_base_url: resolved.embedding_base_url,
            embedding_model: resolved.embedding_model,
            embedding_dimensions: resolved.embedding_dimensions,
            llm_api_key: resolved.llm_api_key,
            llm_base_url: resolved.llm_base_url,
            llm_model: resolved.llm_model,
            chunk_tokens,
            max_chunk_tokens,
            overlap_tokens,
        })
    }
}

pub fn get_binary_dir() -> Result<PathBuf> {
    let current_exe = env::current_exe().context("failed to determine current executable path")?;
    let dir = current_exe
        .parent()
        .context("executable has no parent directory")?
        .to_path_buf();
    Ok(dir)
}

#[derive(Debug)]
struct ConnectionSettings {
    embedding_api_key: Option<String>,
    embedding_base_url: String,
    embedding_model: String,
    /// 请求的向量维度。
    embedding_dimensions: Option<usize>,
    llm_api_key: Option<String>,
    llm_base_url: String,
    llm_model: String,
}

/// 解析 Embedding 与 LLM 两套独立连接配置。
/// 优先级：新独立环境变量 > 新独立配置文件 > 旧共享 OPENAI_* 环境变量 > 旧共享配置文件 > 内置默认值。
fn resolve_connection_settings<F>(file_cfg: &ConfigFile, read_env: F) -> Result<ConnectionSettings>
where
    F: Fn(&str) -> Option<String>,
{
    let env = |key: &str| read_env(key).filter(|value| !value.trim().is_empty());
    // 配置文件中的空字符串同样视为未配置，与空环境变量行为保持一致。
    let file = |value: &Option<String>| value.clone().filter(|inner| !inner.trim().is_empty());

    let normalize_url = |value: String| value.trim_end_matches('/').to_owned();

    let embedding_api_key = env("EMBEDDING_API_KEY")
        .or_else(|| file(&file_cfg.embedding_api_key))
        .or_else(|| env("OPENAI_API_KEY"))
        .or_else(|| file(&file_cfg.openai_api_key));
    let llm_api_key = env("LLM_API_KEY")
        .or_else(|| file(&file_cfg.llm_api_key))
        .or_else(|| env("OPENAI_API_KEY"))
        .or_else(|| file(&file_cfg.openai_api_key));

    let embedding_base_url = normalize_url(
        env("EMBEDDING_BASE_URL")
            .or_else(|| file(&file_cfg.embedding_base_url))
            .or_else(|| env("OPENAI_BASE_URL"))
            .or_else(|| file(&file_cfg.openai_base_url))
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned()),
    );
    let llm_base_url = normalize_url(
        env("LLM_BASE_URL")
            .or_else(|| file(&file_cfg.llm_base_url))
            .or_else(|| env("OPENAI_BASE_URL"))
            .or_else(|| file(&file_cfg.openai_base_url))
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned()),
    );

    let embedding_model = env("EMBEDDING_MODEL")
        .or_else(|| file(&file_cfg.embedding_model))
        .or_else(|| env("OPENAI_EMBEDDING_MODEL"))
        .or_else(|| file(&file_cfg.openai_embedding_model))
        .unwrap_or_else(|| DEFAULT_EMBEDDING_MODEL.to_owned());
    let llm_model = env("LLM_MODEL")
        .or_else(|| file(&file_cfg.llm_model))
        .or_else(|| env("OPENAI_CHAT_MODEL"))
        .or_else(|| file(&file_cfg.openai_chat_model))
        .unwrap_or_else(|| DEFAULT_CHAT_MODEL.to_owned());

    // 维度：环境变量优先于配置文件。
    // 环境变量是字符串，需要解析成数字；非法值直接报错，不静默忽略
    // （否则用户以为生效了，实际仍按服务端默认维度）。
    // 配置文件里的值由 TOML 解析为整数，类型非法时解析阶段即报错。
    let embedding_dimensions = match env("EMBEDDING_DIMENSIONS") {
        Some(raw) => Some(parse_dimensions(&raw)?),
        None => file_cfg.embedding_dimensions,
    };
    if embedding_dimensions == Some(0) {
        bail!("embedding dimensions must be greater than zero");
    }

    Ok(ConnectionSettings {
        embedding_api_key,
        embedding_base_url,
        embedding_model,
        embedding_dimensions,
        llm_api_key,
        llm_base_url,
        llm_model,
    })
}

/// 解析向量维度。必须是正整数。
fn parse_dimensions(raw: &str) -> Result<usize> {
    let trimmed = raw.trim();
    let value: usize = trimmed
        .parse()
        .with_context(|| format!("invalid embedding dimensions: {trimmed:?}"))?;
    if value == 0 {
        bail!("embedding dimensions must be greater than zero");
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn explicit_config_file_is_loaded_and_relative_db_path_resolves_beside_it() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("custom.toml");
        fs::write(&config_path, "db_path = \"custom.db\"\n").unwrap();

        let config = AppConfig::load(None, Some(config_path)).unwrap();

        assert_eq!(config.config_path, dir.path().join("custom.toml"));
        // 相对 db_path 按配置文件所在目录解析，而不是二进制目录。
        assert_eq!(config.db_path, dir.path().join("custom.db"));
    }

    #[test]
    fn missing_explicit_config_file_is_an_error() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("nope.toml");

        let error = AppConfig::load(None, Some(missing.clone())).unwrap_err();

        assert!(error.to_string().contains("config file not found"));
        assert!(error.to_string().contains(&missing.display().to_string()));
    }

    #[test]
    fn embedding_dimensions_come_from_env_or_config_file() {
        // 环境变量优先。
        let resolved = cfg_with_env(
            &[("EMBEDDING_DIMENSIONS", "2048")],
            ConfigFile {
                embedding_dimensions: Some(1024),
                ..ConfigFile::default()
            },
        );
        assert_eq!(resolved.embedding_dimensions, Some(2048));

        // 未设置环境变量时用配置文件的值。
        let resolved = cfg_with_env(
            &[],
            ConfigFile {
                embedding_dimensions: Some(1024),
                ..ConfigFile::default()
            },
        );
        assert_eq!(resolved.embedding_dimensions, Some(1024));

        // 两边都没有则不发送该参数。
        let resolved = cfg_with_env(&[], ConfigFile::default());
        assert_eq!(resolved.embedding_dimensions, None);
    }

    #[test]
    fn invalid_embedding_dimensions_are_rejected() {
        let error = resolve_connection_settings(&ConfigFile::default(), |key| {
            (key == "EMBEDDING_DIMENSIONS").then(|| "abc".to_owned())
        })
        .unwrap_err();
        assert!(error.to_string().contains("invalid embedding dimensions"));

        let error = resolve_connection_settings(&ConfigFile::default(), |key| {
            (key == "EMBEDDING_DIMENSIONS").then(|| "0".to_owned())
        })
        .unwrap_err();
        assert!(error.to_string().contains("greater than zero"));
    }

    fn cfg_with_env(pairs: &[(&str, &str)], file_cfg: ConfigFile) -> ConnectionSettings {
        let pairs = pairs.to_vec();
        resolve_connection_settings(&file_cfg, move |key| {
            pairs
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (*value).to_owned())
        })
        .unwrap()
    }

    #[test]
    fn embedding_and_llm_connections_can_differ() {
        let resolved = cfg_with_env(
            &[
                ("EMBEDDING_API_KEY", "emb-key"),
                ("EMBEDDING_BASE_URL", "https://emb.example.com/v1/"),
                ("EMBEDDING_MODEL", "emb-model"),
                ("LLM_API_KEY", "llm-key"),
                ("LLM_BASE_URL", "https://llm.example.com/v1"),
                ("LLM_MODEL", "llm-model"),
            ],
            ConfigFile::default(),
        );

        assert_eq!(resolved.embedding_api_key.as_deref(), Some("emb-key"));
        assert_eq!(resolved.embedding_base_url, "https://emb.example.com/v1");
        assert_eq!(resolved.embedding_model, "emb-model");
        assert_eq!(resolved.llm_api_key.as_deref(), Some("llm-key"));
        assert_eq!(resolved.llm_base_url, "https://llm.example.com/v1");
        assert_eq!(resolved.llm_model, "llm-model");
    }

    #[test]
    fn legacy_openai_settings_are_fallback() {
        let resolved = cfg_with_env(
            &[
                ("OPENAI_API_KEY", "shared-key"),
                ("OPENAI_BASE_URL", "https://legacy.example.com/v1/"),
                ("OPENAI_EMBEDDING_MODEL", "legacy-emb"),
                ("OPENAI_CHAT_MODEL", "legacy-chat"),
            ],
            ConfigFile::default(),
        );

        assert_eq!(resolved.embedding_api_key.as_deref(), Some("shared-key"));
        assert_eq!(resolved.llm_api_key.as_deref(), Some("shared-key"));
        assert_eq!(resolved.embedding_base_url, "https://legacy.example.com/v1");
        assert_eq!(resolved.llm_base_url, "https://legacy.example.com/v1");
        assert_eq!(resolved.embedding_model, "legacy-emb");
        assert_eq!(resolved.llm_model, "legacy-chat");
    }

    #[test]
    fn split_settings_override_legacy_ones() {
        let resolved = cfg_with_env(
            &[
                ("OPENAI_API_KEY", "shared-key"),
                ("OPENAI_BASE_URL", "https://legacy.example.com/v1"),
                ("EMBEDDING_API_KEY", "emb-key"),
                ("LLM_BASE_URL", "https://llm.example.com/v1"),
            ],
            ConfigFile::default(),
        );

        // Embedding 使用自己的 Key，但 LLM 未单独配置 Key 时仍回退到共享旧 Key。
        assert_eq!(resolved.embedding_api_key.as_deref(), Some("emb-key"));
        assert_eq!(resolved.llm_api_key.as_deref(), Some("shared-key"));
        assert_eq!(resolved.embedding_base_url, "https://legacy.example.com/v1");
        assert_eq!(resolved.llm_base_url, "https://llm.example.com/v1");
    }

    #[test]
    fn defaults_apply_when_nothing_is_configured() {
        let resolved = cfg_with_env(&[], ConfigFile::default());
        assert_eq!(resolved.embedding_base_url, DEFAULT_BASE_URL);
        assert_eq!(resolved.llm_base_url, DEFAULT_BASE_URL);
        assert_eq!(resolved.embedding_model, DEFAULT_EMBEDDING_MODEL);
        assert_eq!(resolved.llm_model, DEFAULT_CHAT_MODEL);
        assert!(resolved.embedding_api_key.is_none());
        assert!(resolved.llm_api_key.is_none());
    }

    #[test]
    fn blank_config_values_fall_back_like_blank_env_vars() {
        let file_cfg = ConfigFile {
            embedding_api_key: Some("   ".to_owned()),
            llm_base_url: Some(String::new()),
            embedding_model: Some("".to_owned()),
            ..ConfigFile::default()
        };
        let resolved = cfg_with_env(&[], file_cfg);

        assert_eq!(resolved.embedding_base_url, DEFAULT_BASE_URL);
        assert_eq!(resolved.llm_base_url, DEFAULT_BASE_URL);
        assert_eq!(resolved.embedding_model, DEFAULT_EMBEDDING_MODEL);
        assert!(resolved.embedding_api_key.is_none());
        assert!(resolved.llm_api_key.is_none());
    }

    #[test]
    fn config_file_values_are_used_before_legacy_env() {
        let file_cfg = ConfigFile {
            embedding_api_key: Some("file-emb".to_owned()),
            llm_base_url: Some("https://file-llm.example.com/v1".to_owned()),
            ..ConfigFile::default()
        };
        let resolved = cfg_with_env(
            &[
                ("OPENAI_API_KEY", "legacy-key"),
                ("OPENAI_BASE_URL", "https://legacy.example.com/v1"),
            ],
            file_cfg,
        );

        assert_eq!(resolved.embedding_api_key.as_deref(), Some("file-emb"));
        assert_eq!(resolved.llm_base_url, "https://file-llm.example.com/v1");
    }
}
