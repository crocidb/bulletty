use std::fmt::Display;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct FeedItem {
    pub title: String,
    pub description: String,
    pub url: String,
    #[serde(flatten)]
    pub source: FeedSource,
    pub author: String,
    pub slug: String,
    pub lastupdated: DateTime<Utc>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,

    #[serde(skip_serializing, skip_deserializing)]
    pub category: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(untagged)]
pub enum FeedSource {
    Url {
        #[serde(rename = "feed_url")]
        url: String,
    },
    Command {
        #[serde(rename = "feed_cmd")]
        cmd: String,
    },
}

impl Default for FeedSource {
    fn default() -> Self {
        Self::Url { url: String::new() }
    }
}

impl Display for FeedSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.inner_str())
    }
}

impl FeedSource {
    pub fn inner_str(&self) -> &String {
        match self {
            Self::Url { url } => url,
            Self::Command { cmd } => cmd,
        }
    }
}
