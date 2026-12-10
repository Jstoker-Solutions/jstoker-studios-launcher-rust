use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PackageKind {
    ArchiveZip,
    InstallerExe,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    pub kind: PackageKind,
    pub download_url: String,
    pub sha256: String,
    pub install_dir: String,
    pub executable: String,
    #[serde(default)]
    pub args: Vec<String>,
}

pub fn load_manifest(path: &Path) -> Result<Vec<GameEntry>, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("Failed to read manifest: {}", e))?;
    serde_json::from_str(&raw).map_err(|e| format!("Invalid manifest JSON: {}", e))
}