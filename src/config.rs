use std::{
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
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
    pub openai_api_key: Option<String>,
    pub openai_base_url: Option<String>,
    pub openai_embedding_model: Option<String>,
    pub openai_chat_model: Option<String>,
    pub chunk_tokens: Option<usize>,
    pub max_chunk_tokens: Option<usize>,
    pub overlap_tokens: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    #[allow(dead_code)]
    pub binary_dir: PathBuf,
    pub db_path: PathBuf,
    pub openai_api_key: Option<String>,
    pub openai_base_url: String,
    pub openai_embedding_model: String,
    pub openai_chat_model: String,
    pub chunk_tokens: usize,
    pub max_chunk_tokens: usize,
    pub overlap_tokens: usize,
}

impl AppConfig {
    pub fn load(cli_db: Option<PathBuf>) -> Result<Self> {
        let binary_dir = get_binary_dir()?;
        let config_file_path = binary_dir.join(CONFIG_FILENAME);

        let file_cfg = if config_file_path.exists() {
            let content = fs::read_to_string(&config_file_path)
                .with_context(|| format!("failed to read config file at {}", config_file_path.display()))?;
            toml::from_str::<ConfigFile>(&content)
                .with_context(|| format!("failed to parse config file at {}", config_file_path.display()))?
        } else {
            ConfigFile::default()
        };

        // Determine DB path: CLI arg > SIDEMEM_DB env > config.toml db_path > binary_dir/sidemem.db
        let db_path = if let Some(cli_db) = cli_db {
            cli_db
        } else if let Ok(env_db) = env::var("SIDEMEM_DB") {
            PathBuf::from(env_db)
        } else if let Some(cfg_db) = file_cfg.db_path {
            let p = Path::new(&cfg_db);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                binary_dir.join(p)
            }
        } else {
            binary_dir.join(DEFAULT_DB_FILENAME)
        };

        // API Key: OPENAI_API_KEY env > config.toml
        let openai_api_key = env::var("OPENAI_API_KEY")
            .ok()
            .or(file_cfg.openai_api_key);

        // Base URL: OPENAI_BASE_URL env > config.toml > default
        let openai_base_url = env::var("OPENAI_BASE_URL")
            .ok()
            .or(file_cfg.openai_base_url)
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
            .trim_end_matches('/')
            .to_owned();

        // Embedding Model: OPENAI_EMBEDDING_MODEL env > config.toml > default
        let openai_embedding_model = env::var("OPENAI_EMBEDDING_MODEL")
            .ok()
            .or(file_cfg.openai_embedding_model)
            .unwrap_or_else(|| DEFAULT_EMBEDDING_MODEL.to_owned());

        // Chat Model: OPENAI_CHAT_MODEL env > config.toml > default
        let openai_chat_model = env::var("OPENAI_CHAT_MODEL")
            .ok()
            .or(file_cfg.openai_chat_model)
            .unwrap_or_else(|| DEFAULT_CHAT_MODEL.to_owned());

        let chunk_tokens = file_cfg.chunk_tokens.unwrap_or(DEFAULT_CHUNK_TOKENS);
        let max_chunk_tokens = file_cfg
            .max_chunk_tokens
            .unwrap_or(DEFAULT_MAX_CHUNK_TOKENS)
            .max(chunk_tokens);
        let overlap_tokens = file_cfg.overlap_tokens.unwrap_or(DEFAULT_OVERLAP_TOKENS);

        Ok(Self {
            binary_dir,
            db_path,
            openai_api_key,
            openai_base_url,
            openai_embedding_model,
            openai_chat_model,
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
