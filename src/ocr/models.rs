//! Model tier → file paths.
//!
//! The files are the PP-OCRv6 ONNX exports that already ship with the
//! orbstack/oar-ocr model cache, so a deployment that had oar-ocr models
//! installed can be reused as-is.

use std::path::{Path, PathBuf};

/// Model tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// Smallest detection + recognition pair; the default tier.
    Tiny,
    /// Larger pair.
    Small,
    /// Largest pair.
    Medium,
}

impl Tier {
    /// Parses the CLI/env spelling.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "tiny" => Some(Tier::Tiny),
            "small" => Some(Tier::Small),
            "medium" => Some(Tier::Medium),
            _ => None,
        }
    }

    /// Canonical spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Tiny => "tiny",
            Tier::Small => "small",
            Tier::Medium => "medium",
        }
    }
}

impl std::fmt::Display for Tier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Resolved model files for one tier.
#[derive(Debug, Clone)]
pub struct ModelPaths {
    /// Detection model.
    pub det: PathBuf,
    /// Recognition model.
    pub rec: PathBuf,
    /// Character dictionary.
    pub dict: PathBuf,
    /// Optional 0/180 text-line classifier.
    pub cls: Option<PathBuf>,
}

/// Why a tier could not be resolved.
#[derive(Debug)]
pub enum ModelError {
    /// No candidate model directory exists.
    NoHome,
    /// The directory exists but lacks files.
    Missing {
        /// Directory that was searched.
        home: PathBuf,
        /// Missing file names.
        files: Vec<String>,
    },
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ModelError::NoHome => f.write_str("no OCR model directory found"),
            ModelError::Missing { home, files } => {
                write!(f, "OCR models missing in {}: {}", home.display(), files.join(", "))
            }
        }
    }
}

impl std::error::Error for ModelError {}

/// Candidate model directory, highest priority first:
/// `$ANYDOC_MODELS`, `$OAR_HOME`, `/usr/share/librapture/oar-home`
/// (deb 布局，架构无关数据按 FHS 放 share), `/usr/lib/ocrscan/oar-home`
/// (ocrscan deb 旧布局，兼容), `~/.anydoc-ocr/oar-home`, `~/.oar`.
pub fn default_home() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("ANYDOC_MODELS")
        && !dir.is_empty()
        && Path::new(&dir).is_dir()
    {
        return Some(PathBuf::from(dir));
    }
    if let Ok(dir) = std::env::var("OAR_HOME")
        && !dir.is_empty()
        && Path::new(&dir).is_dir()
    {
        return Some(PathBuf::from(dir));
    }
    // Delivered engine layout first: bin/anydoc beside lib/ and models/, so a
    // package's own .mnn files win over a system ONNX-only model cache.
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("../models"));
        candidates.push(dir.join("models"));
    }
    candidates.push(PathBuf::from("/usr/share/librapture/oar-home"));
    candidates.push(PathBuf::from("/usr/lib/ocrscan/oar-home"));
    if let Ok(home) = std::env::var("HOME") {
        candidates.push(PathBuf::from(&home).join(".anydoc-ocr/oar-home"));
        candidates.push(PathBuf::from(&home).join(".oar"));
    }
    candidates.into_iter().find(|dir| dir.is_dir())
}

/// File names a tier needs. `dict` differs between tiny and small/medium.
pub fn files_for(tier: Tier) -> [(&'static str, &'static str, &'static str); 1] {
    match tier {
        Tier::Tiny => {
            [("pp-ocrv6_tiny_det.onnx", "pp-ocrv6_tiny_rec.onnx", "ppocrv6_tiny_dict.txt")]
        }
        Tier::Small => [("pp-ocrv6_small_det.onnx", "pp-ocrv6_small_rec.onnx", "ppocrv6_dict.txt")],
        Tier::Medium => {
            [("pp-ocrv6_medium_det.onnx", "pp-ocrv6_medium_rec.onnx", "ppocrv6_dict.txt")]
        }
    }
}

/// Resolved MNN model files for one tier.
///
/// The dictionary is shared with the ONNX export; only the two network graphs
/// differ. `MNNConvert` writes `pp-ocrv6_<tier>_det.mnn` and
/// `pp-ocrv6_<tier>_rec.mnn` next to the ONNX files.
#[derive(Debug, Clone)]
pub struct MnnModelPaths {
    /// Detection graph converted to MNN flatbuffer.
    pub det: PathBuf,
    /// Recognition graph converted to MNN flatbuffer.
    pub rec: PathBuf,
    /// Character dictionary (the same file qppocr reads).
    pub dict: PathBuf,
}

/// Missing MNN files for a tier in `home`.
pub fn mnn_missing(tier: Tier, home: &Path) -> Vec<String> {
    let [(_, _, dict)] = files_for(tier);
    [mnn_name(tier, "det"), mnn_name(tier, "rec"), dict.to_string()]
        .into_iter()
        .filter(|name| !home.join(name).is_file())
        .collect()
}

/// Resolves the MNN model files for a tier.
pub fn mnn_paths_for(tier: Tier, home: &Path) -> Result<MnnModelPaths, ModelError> {
    let gaps = mnn_missing(tier, home);
    if !gaps.is_empty() {
        return Err(ModelError::Missing { home: home.to_path_buf(), files: gaps });
    }
    let [(_, _, dict)] = files_for(tier);
    Ok(MnnModelPaths {
        det: home.join(mnn_name(tier, "det")),
        rec: home.join(mnn_name(tier, "rec")),
        dict: home.join(dict),
    })
}

/// MNN conversion target for one graph (`det` or `rec`).
fn mnn_name(tier: Tier, stage: &str) -> String {
    format!("pp-ocrv6_{}_{stage}.mnn", tier.as_str())
}

/// Missing files for a tier in `home`.
pub fn missing(tier: Tier, home: &Path) -> Vec<String> {
    let [(det, rec, dict)] = files_for(tier);
    [det, rec, dict]
        .into_iter()
        .filter(|name| !home.join(name).is_file())
        .map(str::to_string)
        .collect()
}

/// Resolves model paths for a tier.
pub fn paths_for(tier: Tier, home: &Path) -> Result<ModelPaths, ModelError> {
    let gaps = missing(tier, home);
    if !gaps.is_empty() {
        return Err(ModelError::Missing { home: home.to_path_buf(), files: gaps });
    }
    let [(det, rec, dict)] = files_for(tier);
    let cls = ["pp-lcnet_x0_25_textline_ori.onnx", "textline_ori.onnx"]
        .into_iter()
        .map(|name| home.join(name))
        .find(|path| path.is_file());
    Ok(ModelPaths { det: home.join(det), rec: home.join(rec), dict: home.join(dict), cls })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mnn_paths_require_converted_graphs_and_dict() {
        let dir = std::env::temp_dir().join(format!("anydoc-mnn-models-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let error = mnn_paths_for(Tier::Tiny, &dir).unwrap_err();
        assert!(matches!(error, ModelError::Missing { .. }));
        let gaps = mnn_missing(Tier::Tiny, &dir);
        assert!(gaps.contains(&"pp-ocrv6_tiny_det.mnn".to_string()));
        assert!(gaps.contains(&"ppocrv6_tiny_dict.txt".to_string()));

        for name in ["pp-ocrv6_tiny_det.mnn", "pp-ocrv6_tiny_rec.mnn", "ppocrv6_tiny_dict.txt"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        let paths = mnn_paths_for(Tier::Tiny, &dir).unwrap();
        assert_eq!(paths.det, dir.join("pp-ocrv6_tiny_det.mnn"));
        assert_eq!(paths.rec, dir.join("pp-ocrv6_tiny_rec.mnn"));
        assert_eq!(paths.dict, dir.join("ppocrv6_tiny_dict.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
