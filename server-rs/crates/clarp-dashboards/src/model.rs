//! A dashboard's manifest, where it was found, and the requests that change one.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `dashboard.json`, or the manifest read from `<id>.json`.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Manifest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub order: Option<i64>,
    #[serde(default)]
    pub refresh_interval_sec: Option<u64>,
    #[serde(default)]
    pub html: Option<String>,
    #[serde(default)]
    pub html_file: Option<String>,
    #[serde(default)]
    pub spec: Option<Value>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub action_command: Option<String>,
}

impl Manifest {
    /// The live generator, when one is set.
    pub fn command(&self) -> Option<&str> {
        self.command
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
    }

    /// The action handler, when one is set.
    pub fn action_command(&self) -> Option<&str> {
        self.action_command
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
    }
}

/// Which of the three drop-in forms a dashboard was found in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    HtmlFile(PathBuf),
    JsonFile(PathBuf),
    Directory(PathBuf),
}

/// A dashboard found under the root.
#[derive(Debug, Clone)]
pub struct Dashboard {
    pub id: String,
    pub source: Source,
    pub manifest: Manifest,
    pub updated_at: i64,
}

impl Dashboard {
    /// Where the dashboard's commands run: its folder, or the folder its file is in.
    pub fn working_dir(&self, root: &Path) -> PathBuf {
        match &self.source {
            Source::Directory(dir) => dir.clone(),
            Source::HtmlFile(p) | Source::JsonFile(p) => p.parent().unwrap_or(root).to_path_buf(),
        }
    }

    /// The HTML file an `html` dashboard without inline HTML is read from.
    pub fn html_path(&self, root: &Path) -> PathBuf {
        match &self.source {
            Source::HtmlFile(p) => p.clone(),
            Source::Directory(dir) => {
                let rel = self.manifest.html_file.as_deref().unwrap_or("index.html");
                dir.join(rel)
            }
            Source::JsonFile(p) => {
                let rel = self.manifest.html_file.as_deref().unwrap_or("index.html");
                p.parent().unwrap_or(root).join(rel)
            }
        }
    }
}

/// `PUT /dashboards/{id}`.
#[derive(Debug, Deserialize)]
pub struct UpsertRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub order: Option<i64>,
    #[serde(default)]
    pub refresh_interval_sec: Option<u64>,
    #[serde(default)]
    pub html: Option<String>,
    #[serde(default)]
    pub spec: Option<Value>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub action_command: Option<String>,
}

/// `POST /dashboards/{id}/action`.
#[derive(Debug, Deserialize)]
pub struct ActionRequest {
    pub action: String,
    #[serde(default)]
    pub payload: Value,
}
