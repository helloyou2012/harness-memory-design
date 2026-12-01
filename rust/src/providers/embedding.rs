//! Embedding provider trait + deterministic mock.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::error::{MemoryError, Result};

pub trait Embedder {
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;
    fn model_id(&self) -> &str;
    fn dim(&self) -> usize;
}

/// Deterministic embedder for tests. Unknown texts produce zero vectors.
pub struct MockEmbedder {
    model: String,
    dim: usize,
    vectors: Mutex<HashMap<String, Vec<f32>>>,
}

impl MockEmbedder {
    pub fn new(model: impl Into<String>, dim: usize) -> Self {
        Self {
            model: model.into(),
            dim,
            vectors: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_vector(self, text: impl Into<String>, vector: Vec<f32>) -> Self {
        self.vectors
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(text.into(), vector);
        self
    }
}

impl Embedder for MockEmbedder {
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let vectors = self
            .vectors
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        texts
            .iter()
            .map(|text| {
                let vector = vectors
                    .get(text)
                    .cloned()
                    .unwrap_or_else(|| vec![0.0; self.dim]);
                if vector.len() != self.dim {
                    return Err(MemoryError::Other(format!(
                        "embedding dim {} != configured {}",
                        vector.len(),
                        self.dim
                    )));
                }
                Ok(vector)
            })
            .collect()
    }

    fn model_id(&self) -> &str {
        &self.model
    }

    fn dim(&self) -> usize {
        self.dim
    }
}
