//! Model-directory configuration (D5.4): a config file with env-var
//! override, so a configured install needs no env vars and CI can still
//! point every backend at its models with `SORYN_*_MODEL_DIR`.
//!
//! Resolution is a pure function — [`ModelDirs::resolve`] takes the
//! file-parsed dirs and an env lookup, and per model kind the env value
//! wins when present. The file is TOML with one `[models]` table; the
//! namespace leaves room for the stage-6 settings store to grow other
//! sections around it without a format migration.
//!
//! ```toml
//! [models]
//! chat = "models/qwen2-1.5b-instruct"
//! embedding = "models/all-MiniLM-L6-v2"
//! transcribe = "models/whisper-base"
//! vision = "models/clip-vit-base"
//! ```
//!
//! A missing config file is a normal state (the zero-config install);
//! a present-but-unparsable one is a typed error, never silence.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::capability::{
    CHAT_MODEL_DIR_ENV, EMBEDDING_MODEL_DIR_ENV, PLANNER_MODEL_DIR_ENV, TRANSCRIBE_MODEL_DIR_ENV,
    VISION_MODEL_DIR_ENV,
};
use crate::error::{AiError, AiResult};

/// Config file name, resolved exe-adjacent first, then the working
/// directory. `SORYN_CONFIG` overrides the whole path — CI and
/// multi-instance runs point at an explicit file that way.
pub const CONFIG_FILE: &str = "soryn.toml";
pub const CONFIG_PATH_ENV: &str = "SORYN_CONFIG";

/// Model directories as configured. Every field optional: a `None`
/// kind keeps that backend on its existing zero-config path (the
/// unavailable stub or the deterministic fallback) — degradation is
/// the design, and an unconfigured kind is not an error.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct ModelDirs {
    /// Candle chat model directory (`chat` feature).
    #[serde(default)]
    pub chat: Option<PathBuf>,
    /// Sentence-transformer embedding model directory (`embeddings`
    /// feature): `model.onnx` + `tokenizer.json`.
    #[serde(default)]
    pub embedding: Option<PathBuf>,
    /// Whisper ONNX model directory (`transcribe` feature).
    #[serde(default)]
    pub transcribe: Option<PathBuf>,
    /// CLIP / PaddleOCR model directory (`vision` feature).
    #[serde(default)]
    pub vision: Option<PathBuf>,
    /// Local-LLM planner model directory (`planner` feature, D1.1).
    /// Same layout contract as `chat`; defaults to the chat directory
    /// when absent (one model stack serves both roles).
    #[serde(default)]
    pub planner: Option<PathBuf>,
}

/// The `[models]` table — the only section this crate reads from
/// `soryn.toml` today; later sections are ignored by the parser.
#[derive(Debug, Default, Deserialize)]
struct ModelsSection {
    #[serde(default)]
    models: ModelDirs,
}

impl ModelDirs {
    /// Pure resolution: file values first, env override per kind.
    /// `env` receives the `SORYN_*_MODEL_DIR` variable names so tests
    /// inject a lookup instead of touching process state.
    pub fn resolve(config: &Self, env: impl Fn(&str) -> Option<OsString>) -> Self {
        let from_env = |key: &str| env(key).map(PathBuf::from);
        Self {
            chat: from_env(CHAT_MODEL_DIR_ENV).or_else(|| config.chat.clone()),
            embedding: from_env(EMBEDDING_MODEL_DIR_ENV).or_else(|| config.embedding.clone()),
            transcribe: from_env(TRANSCRIBE_MODEL_DIR_ENV).or_else(|| config.transcribe.clone()),
            vision: from_env(VISION_MODEL_DIR_ENV).or_else(|| config.vision.clone()),
            // The planner serves from the chat model unless it has its
            // own directory configured — one model stack is the norm.
            planner: from_env(PLANNER_MODEL_DIR_ENV)
                .or_else(|| config.planner.clone())
                .or_else(|| from_env(CHAT_MODEL_DIR_ENV))
                .or_else(|| config.chat.clone()),
        }
    }

    /// Load `soryn.toml` (default location or `SORYN_CONFIG`) and apply
    /// the process env overrides. Fallible on purpose: a config file
    /// that fails to parse is a startup error naming the path, never a
    /// silently ignored config the user thought was live. UI code that
    /// wants explicit control builds [`ModelDirs`] itself and passes it
    /// to the `*_from_dirs` assembly functions.
    pub fn load() -> AiResult<Self> {
        let file_dirs = load_config_file(&default_config_path())?;
        Ok(Self::resolve(&file_dirs, |key| std::env::var_os(key)))
    }

    /// D6.4: delete the model files this configuration points at, and
    /// return the bytes removed. The privacy dashboard's model-files
    /// row is the only caller. Deliberately conservative because the
    /// directories are user-configured: only regular files directly
    /// inside each directory are removed — never a subdirectory, never
    /// a symlink, never the directory itself. A directory that does
    /// not exist is already-clear (skipped); the same directory
    /// configured twice (planner defaults to chat's) deletes once.
    /// Re-acquisition re-downloads the models; nothing else on disk
    /// is touched.
    pub fn delete_files(&self) -> AiResult<u64> {
        let mut removed = 0u64;
        let dirs: [Option<&PathBuf>; 5] = [
            self.chat.as_ref(),
            self.embedding.as_ref(),
            self.transcribe.as_ref(),
            self.vision.as_ref(),
            self.planner.as_ref(),
        ];
        for dir in dirs.into_iter().flatten() {
            let entries = match std::fs::read_dir(dir) {
                Ok(entries) => entries,
                // Already clear — the honest absent state.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(AiError::Io(format!("{}: {error}", dir.display())));
                }
            };
            for entry in entries {
                let entry =
                    entry.map_err(|error| AiError::Io(format!("{}: {error}", dir.display())))?;
                let is_file = entry
                    .file_type()
                    .map(|file_type| file_type.is_file())
                    .map_err(|error| AiError::Io(format!("{}: {error}", dir.display())))?;
                if !is_file {
                    continue;
                }
                let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
                std::fs::remove_file(entry.path())
                    .map_err(|error| AiError::Io(format!("{}: {error}", entry.path().display())))?;
                removed += size;
            }
        }
        Ok(removed)
    }
}

/// The config path the loader uses: `SORYN_CONFIG` when set, else the
/// first existing `soryn.toml` beside the executable or in the working
/// directory, else the working-directory path (absent files parse as
/// the default config, so this is the zero-config default, not an
/// error path).
///
/// Delegates to `soryn-core`'s shared resolver: the stage-6 settings
/// store reads the `[settings]` section of the *same* file, so both
/// crates must resolve one path, not two.
pub fn default_config_path() -> PathBuf {
    soryn_core::config_path::default_config_path()
}

/// Parse a config file into the resolved-from-file [`ModelDirs`].
/// Absent file: the default (all-`None`) — a fresh install is a normal
/// state. Present but unparsable: a typed error naming the path, never
/// a silently ignored config the user thought was live.
pub fn load_config_file(path: &Path) -> AiResult<ModelDirs> {
    if !path.exists() {
        return Ok(ModelDirs::default());
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|e| AiError::Io(format!("{}: {e}", path.display())))?;
    let section: ModelsSection = toml::from_str(&raw)
        .map_err(|e| AiError::InvalidInput(format!("{}: {e}", path.display())))?;
    Ok(section.models)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Env lookup for tests: a boxed closure over a small map, so no
    /// test touches process-wide state.
    fn env_from<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |key: &str| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| OsString::from(*v))
        }
    }

    fn config_with(chat: &str, embedding: &str) -> ModelDirs {
        ModelDirs {
            chat: Some(chat.into()),
            embedding: Some(embedding.into()),
            transcribe: None,
            vision: None,
            // Unset here: the resolve() fallback chain (planner dir →
            // chat dir) is what the precedence tests assert.
            planner: None,
        }
    }

    #[test]
    fn no_config_no_env_resolves_to_all_none() {
        let dirs = ModelDirs::resolve(&ModelDirs::default(), env_from(&[]));
        assert_eq!(dirs, ModelDirs::default());
    }

    #[test]
    fn config_file_values_load_when_no_env() {
        let dirs = ModelDirs::resolve(&config_with("models/chat", "models/embed"), env_from(&[]));
        assert_eq!(dirs.chat, Some(PathBuf::from("models/chat")));
        assert_eq!(dirs.embedding, Some(PathBuf::from("models/embed")));
        assert_eq!(dirs.transcribe, None);
        assert_eq!(dirs.vision, None);
    }

    /// The override-precedence contract: env wins per kind, and only
    /// for the kinds it names — a single `SORYN_CHAT_MODEL_DIR` must
    /// not blank the file's embedding directory. The planner has no
    /// file value here, so it falls back to the chat directory — one
    /// model stack serves both roles (D1.1).
    #[test]
    fn env_overrides_config_per_kind() {
        let dirs = ModelDirs::resolve(
            &config_with("models/chat", "models/embed"),
            env_from(&[(CHAT_MODEL_DIR_ENV, "models/from-env")]),
        );
        assert_eq!(dirs.chat, Some(PathBuf::from("models/from-env")));
        assert_eq!(dirs.embedding, Some(PathBuf::from("models/embed")));
        assert_eq!(dirs.planner, Some(PathBuf::from("models/from-env")));
    }

    /// The planner keeps its own directory when configured, and the
    /// explicit planner env var beats the chat directory fallback.
    #[test]
    fn planner_dir_resolves_own_config_env_then_chat_fallback() {
        // Explicit planner config wins over the chat dir.
        let with_own = ModelDirs {
            planner: Some("models/planner".into()),
            ..config_with("models/chat", "models/embed")
        };
        let dirs = ModelDirs::resolve(&with_own, env_from(&[]));
        assert_eq!(dirs.planner, Some(PathBuf::from("models/planner")));

        // The planner env var beats the file's chat dir.
        let dirs = ModelDirs::resolve(
            &config_with("models/chat", "models/embed"),
            env_from(&[(PLANNER_MODEL_DIR_ENV, "models/planner-env")]),
        );
        assert_eq!(dirs.planner, Some(PathBuf::from("models/planner-env")));

        // No planner anywhere: the chat dir is the planner's model.
        let dirs = ModelDirs::resolve(&config_with("models/chat", "models/embed"), env_from(&[]));
        assert_eq!(dirs.planner, Some(PathBuf::from("models/chat")));
    }

    #[test]
    fn env_works_without_any_config_file() {
        let dirs = ModelDirs::resolve(
            &ModelDirs::default(),
            env_from(&[
                (TRANSCRIBE_MODEL_DIR_ENV, "/tmp/whisper"),
                (VISION_MODEL_DIR_ENV, "/tmp/clip"),
            ]),
        );
        assert_eq!(dirs.transcribe, Some(PathBuf::from("/tmp/whisper")));
        assert_eq!(dirs.vision, Some(PathBuf::from("/tmp/clip")));
        assert_eq!(dirs.chat, None);
    }

    #[test]
    fn config_file_parses_every_model_kind() {
        let path =
            std::env::temp_dir().join(format!("soryn-config-test-{}.toml", std::process::id()));
        std::fs::write(
            &path,
            "[models]\nchat = 'm/chat'\nembedding = 'm/embed'\ntranscribe = 'm/whisper'\nvision = 'm/clip'\n",
        )
        .expect("write config");
        let dirs = load_config_file(&path).expect("parses");
        assert_eq!(
            dirs,
            ModelDirs {
                chat: Some("m/chat".into()),
                embedding: Some("m/embed".into()),
                transcribe: Some("m/whisper".into()),
                vision: Some("m/clip".into()),
                planner: None,
            }
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn missing_config_file_is_the_default_not_an_error() {
        let path = std::env::temp_dir().join("soryn-config-definitely-absent.toml");
        std::fs::remove_file(&path).ok();
        assert_eq!(load_config_file(&path).unwrap(), ModelDirs::default());
    }

    #[test]
    fn unparsable_config_fails_typed_with_the_path() {
        let path =
            std::env::temp_dir().join(format!("soryn-config-bad-{}.toml", std::process::id()));
        std::fs::write(&path, "[models\nchat = ").expect("write config");
        let err = load_config_file(&path).expect_err("bad toml is a typed error");
        assert!(
            matches!(err, AiError::InvalidInput(ref m) if m.contains(path.to_string_lossy().as_ref())),
            "error names the config path, got {err:?}"
        );
        std::fs::remove_file(&path).ok();
    }

    /// Load + resolve together, driven through a real temp file with a
    /// fake env: the full path the assembly functions take, minus the
    /// process-env touch.
    #[test]
    fn load_then_resolve_gives_env_the_final_word() {
        let path =
            std::env::temp_dir().join(format!("soryn-config-e2e-{}.toml", std::process::id()));
        std::fs::write(&path, "[models]\nchat = 'm/from-file'\n").expect("write config");
        let file_dirs = load_config_file(&path).expect("parses");
        let dirs = ModelDirs::resolve(&file_dirs, env_from(&[(CHAT_MODEL_DIR_ENV, "m/from-env")]));
        assert_eq!(dirs.chat, Some(PathBuf::from("m/from-env")));
        std::fs::remove_file(&path).ok();
    }
}
