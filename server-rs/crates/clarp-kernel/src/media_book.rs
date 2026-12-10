use super::*;

/// A published file, as the Host keeps it: one item of the log of the agent that published
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asset {
    pub asset_id: String,
    pub session: String,
    pub source_name: String,
    /// What its bytes are, as a number that only these bytes have.
    pub sha256: String,
    /// The extension its bytes are kept under, with its dot.
    pub extension: String,
    pub mime_type: String,
    pub bytes: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub caption: String,
    pub created_by: String,
    pub created_at: i64,
    /// It came along with an agent that moved here, because the agent's conversation or
    /// library names it, and the Host it came from did not say it is the agent's own: a
    /// picture another agent published, most often. It is kept and served under its id like
    /// any other. It is not in the agent's gallery, and no artifact of the agent's is made
    /// of it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub named_only: bool,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(truth: &bool) -> bool {
    !*truth
}

/// The name a file's bytes are kept under: what they are, and the extension of their kind.
/// The extension is for a person who looks at the disk; one that is not plain letters and
/// digits is left off, since a store takes plain names only.
pub fn blob_name(sha256: &str, extension: &str) -> String {
    if extension.is_ascii() {
        format!("{sha256}{extension}")
    } else {
        sha256.to_string()
    }
}

impl Asset {
    /// The name its bytes are kept under.
    pub fn blob(&self) -> String {
        blob_name(&self.sha256, &self.extension)
    }

    /// The row the apps and the agent's tool are given. An image comes with the Markdown
    /// that shows it in a chat; anything else is linked, not shown.
    pub fn public(&self) -> Value {
        let named = [&self.caption, &self.source_name]
            .into_iter()
            .find(|text| !text.is_empty())
            .map_or("file", String::as_str);
        let markdown = if is_image(&self.mime_type) {
            format!(
                "![{}](clarp-media://asset/{})",
                markdown_alt(named),
                self.asset_id
            )
        } else {
            String::new()
        };
        json!({
            "asset_id": self.asset_id,
            "session": self.session,
            "source_name": self.source_name,
            "file_name": self.source_name,
            "mime_type": self.mime_type,
            "bytes": self.bytes,
            "size_bytes": self.bytes,
            "width": self.width,
            "height": self.height,
            "caption": self.caption,
            "created_by": if self.created_by.is_empty() { "agent" } else { &self.created_by },
            "created_at": self.created_at,
            "url": format!("/media/{}", self.asset_id),
            "uri": format!("clarp-media://asset/{}", self.asset_id),
            "markdown": markdown,
            "favorite": false,
            "favorite_at": null,
            "used_as": [],
        })
    }
}

/// The files an agent published, in the order it published them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MediaBook {
    assets: Vec<Arc<Asset>>,
    places: HashMap<String, usize>,
}

impl MediaBook {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes a published file as the log has it. One that is there already is replaced.
    pub fn apply(&mut self, asset: &Asset) {
        self.apply_owned(asset.clone());
    }

    /// Takes an owned published file from log replay without cloning its payload.
    pub fn apply_owned(&mut self, asset: Asset) {
        match self.places.get(&asset.asset_id) {
            Some(&place) => self.assets[place] = Arc::new(asset),
            None => {
                self.places
                    .insert(asset.asset_id.clone(), self.assets.len());
                self.assets.push(Arc::new(asset));
            }
        }
    }

    /// A file the book has under this id, the agent's own or one that came along with it.
    pub fn get(&self, asset_id: &str) -> Option<&Asset> {
        self.places
            .get(asset_id)
            .map(|&place| self.assets[place].as_ref())
    }

    /// A file the agent published itself: what an artifact of its may be made of.
    pub fn own(&self, asset_id: &str) -> Option<&Asset> {
        self.get(asset_id).filter(|asset| !asset.named_only)
    }

    /// The agent's own images, the newest first, `limit` at most: its gallery.
    pub fn images(&self, limit: usize) -> Vec<&Asset> {
        let mut images: Vec<&Asset> = self
            .assets
            .iter()
            .map(Arc::as_ref)
            .filter(|asset| is_image(&asset.mime_type) && !asset.named_only)
            .collect();
        // Of two published in the same instant, the one published first comes first.
        images.sort_by_key(|asset| std::cmp::Reverse(asset.created_at));
        images.truncate(limit);
        images
    }

    pub fn assets(&self) -> impl Iterator<Item = &Asset> {
        self.assets.iter().map(Arc::as_ref)
    }

    pub fn len(&self) -> usize {
        self.assets.len()
    }

    /// Releases unused capacity after log replay so cached views hold minimal memory.
    pub fn shrink_to_fit(&mut self) {
        self.assets.shrink_to_fit();
        self.places.shrink_to_fit();
    }

    pub fn is_empty(&self) -> bool {
        self.assets.is_empty()
    }
}

