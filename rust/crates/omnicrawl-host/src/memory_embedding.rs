//! 把宿主现有的向量渠道、缓存与失败冷却适配成记忆向量索引的 [`MemoryEmbedder`]。
//!
//! 不在 `omnicrawl-session` 里引 HTTP 依赖：会话层只认「文本 → 向量」接口，
//! 批处理上限、缓存复用、冷却与传输实现全部留在宿主的 `EmbeddingOptions` 上。

use std::collections::HashMap;
use std::sync::Arc;
use sha2::{Digest, Sha256};

use omnicrawl_session::MemoryEmbedder;

use crate::embedding_client::{clamp_input, EmbeddingChannel, EmbeddingOptions};

/// 复用 [`EmbeddingOptions`] 的渠道与缓存，供单个记忆作用域挂载使用。
pub struct StoreMemoryEmbedder {
    options: Arc<EmbeddingOptions>,
    channel: EmbeddingChannel,
}

impl StoreMemoryEmbedder {
    pub fn new(options: Arc<EmbeddingOptions>, channel: EmbeddingChannel) -> Self {
        Self { options, channel }
    }
}

impl MemoryEmbedder for StoreMemoryEmbedder {
    fn fingerprint(&self) -> String {
        format!("{:x}", Sha256::digest(self.channel.fingerprint().as_bytes()))
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let fingerprint = self.fingerprint();
        let mut positions = HashMap::<String, usize>::new();
        let mut resolved: Vec<Option<Arc<Vec<f32>>>> = vec![None; texts.len()];
        let mut pending: Vec<(Vec<usize>, String, String)> = Vec::new();
        for (index, raw) in texts.iter().enumerate() {
            let text = clamp_input(raw);
            let key = format!("{fingerprint}|m:{:x}", Sha256::digest(text.as_bytes()));
            if let Some(vector) = self.options.cache.get(&key) {
                resolved[index] = Some(vector);
                continue;
            }
            if let Some(&position) = positions.get(&key) {
                pending[position].0.push(index);
            } else {
                positions.insert(key.clone(), pending.len());
                pending.push((vec![index], key, text));
            }
        }

        if !pending.is_empty() {
            if self.options.cooling_down() {
                return Err("向量服务处于冷却期。".to_string());
            }
            let mut dimension = self.channel.dimensions.max(0) as usize;
            let batch_size = self.channel.batch_size.max(1);
            for batch in pending.chunks(batch_size) {
                let inputs: Vec<String> = batch.iter().map(|(_, _, text)| text.clone()).collect();
                let vectors = match self.options.client.embed(&self.channel, &inputs) {
                    Ok(vectors) => vectors,
                    Err(error) => {
                        self.options.record_failure();
                        return Err(error);
                    }
                };
                if vectors.len() != batch.len() {
                    self.options.record_failure();
                    return Err(format!(
                        "向量服务返回 {} 条向量，期望 {} 条。",
                        vectors.len(),
                        batch.len()
                    ));
                }
                for ((indices, key, _), vector) in batch.iter().zip(vectors.into_iter()) {
                    if dimension == 0 {
                        dimension = vector.len();
                    }
                    if vector.len() != dimension || vector.iter().all(|v| *v == 0.0) || vector.iter().any(|value| !value.is_finite()) {
                        self.options.record_failure();
                        return Err("嵌入服务返回的向量维度或数值无效。".to_string());
                    }
                    let vector = Arc::new(vector);
                    self.options.cache.put(key.clone(), Arc::clone(&vector));
                    for index in indices {
                        resolved[*index] = Some(Arc::clone(&vector));
                    }
                }
            }
            self.options.clear_failure();
        }

        resolved
            .into_iter()
            .map(|vector| {
                vector
                    .map(|value| (*value).clone())
                    .ok_or_else(|| "向量结果缺失。".to_string())
            })
            .collect()
    }
}
