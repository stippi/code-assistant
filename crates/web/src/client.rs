use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageMetadata {
    pub date: Option<String>,
    pub domain_score: u8, // 0-100
    pub page_type: PageType,
}

impl Default for PageMetadata {
    fn default() -> Self {
        Self {
            date: None,
            domain_score: 50, // Neutral score for now
            page_type: PageType::Other,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PageType {
    Documentation,
    Blog,
    Forum,
    Academic,
    Other,
}
