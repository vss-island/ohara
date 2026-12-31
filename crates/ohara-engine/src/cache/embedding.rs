use async_trait::async_trait;
use lru::LruCache;
use ohara_core::{EmbeddingProvider, OhraError};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// LRU cache keyed by `blake3(model_id ":" text)` → shared embedding vector.
///
/// Thread-safe: wraps the inner [`LruCache`] in a [`Mutex`] so it can be
/// shared across async tasks via `Arc<EmbeddingCache>`.
///
/// One cache instance is scoped to a single model id; do not share across models.
pub struct EmbeddingCache {
    model_id: String,
    inner: Mutex<LruCache<[u8; 32], Arc<Vec<f32>>>>,
    /// Number of `get` calls that found an entry.
    hits: AtomicU64,
}

impl EmbeddingCache {
    /// Create a new cache for `model_id` with the given LRU `capacity`.
    ///
    /// If `capacity` is 0 it is promoted to 1 so the `NonZeroUsize`
    /// constructor cannot fail.  The `expect` below documents that invariant
    /// rather than recovering from an actual runtime condition.
    #[allow(clippy::expect_used)]
    // INVARIANT: capacity.max(1) >= 1, so NonZeroUsize::new always succeeds here.
    pub fn new(model_id: impl Into<String>, capacity: usize) -> Self {
        let cap = NonZeroUsize::new(capacity.max(1)).expect("capacity is non-zero");
        Self {
            model_id: model_id.into(),
            inner: Mutex::new(LruCache::new(cap)),
            hits: AtomicU64::new(0),
        }
    }

    fn cache_key(&self, text: &str) -> [u8; 32] {
        let input = format!("{}:{}", self.model_id, text);
        *blake3::hash(input.as_bytes()).as_bytes()
    }

    /// Look up `text` in the cache; returns `None` on miss or poisoned lock.
    pub fn get(&self, text: &str) -> Option<Arc<Vec<f32>>> {
        let key = self.cache_key(text);
        let mut g = self.inner.lock().ok()?;
        g.get(&key).cloned().inspect(|_| {
            self.hits.fetch_add(1, Ordering::Relaxed);
        })
    }

    /// Number of `get` calls that found an entry.
    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    /// Insert `value` for `text`, evicting the LRU entry if at capacity.
    /// Silently no-ops on a poisoned lock so the caller re-embeds on next access.
    pub fn put(&self, text: &str, value: Arc<Vec<f32>>) {
        let key = self.cache_key(text);
        if let Ok(mut g) = self.inner.lock() {
            g.put(key, value);
        }
    }
}

/// Decorator over an [`EmbeddingProvider`] for search queries: answers from
/// an [`EmbeddingCache`] and asks `inner` once, for the misses only.
///
/// For queries only. Indexing embeds every text once, so routing it through
/// here would only evict the queries worth keeping.
pub struct CachedQueryEmbedder {
    inner: Arc<dyn EmbeddingProvider>,
    cache: EmbeddingCache,
}

impl CachedQueryEmbedder {
    /// Wrap `inner` with a cache of at most `capacity` query embeddings.
    pub fn new(inner: Arc<dyn EmbeddingProvider>, capacity: usize) -> Self {
        let cache = EmbeddingCache::new(inner.model_id(), capacity);
        Self { inner, cache }
    }
}

#[async_trait]
impl EmbeddingProvider for CachedQueryEmbedder {
    fn dimension(&self) -> usize {
        self.inner.dimension()
    }

    fn model_id(&self) -> &str {
        self.inner.model_id()
    }

    async fn embed_batch(&self, texts: &[String]) -> ohara_core::Result<Vec<Vec<f32>>> {
        let mut found: Vec<Option<Arc<Vec<f32>>>> =
            texts.iter().map(|text| self.cache.get(text)).collect();
        let missing: Vec<usize> = (0..found.len()).filter(|i| found[*i].is_none()).collect();
        if !missing.is_empty() {
            let misses: Vec<String> = missing.iter().map(|i| texts[*i].clone()).collect();
            let vectors = self.inner.embed_batch(&misses).await?;
            if vectors.len() != misses.len() {
                return Err(OhraError::Embedding(format!(
                    "embedder returned {} vectors for {} texts",
                    vectors.len(),
                    misses.len()
                )));
            }
            for (i, vector) in missing.into_iter().zip(vectors) {
                let vector = Arc::new(vector);
                self.cache.put(&texts[i], vector.clone());
                found[i] = Some(vector);
            }
        }
        Ok(found
            .into_iter()
            .flatten()
            .map(Arc::unwrap_or_clone)
            .collect())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Embeds a text as its length and records every batch; returns no
    /// vectors at all when `broken`.
    #[derive(Default)]
    struct LengthEmbedder {
        batches: Mutex<Vec<Vec<String>>>,
        broken: bool,
    }

    #[async_trait]
    impl EmbeddingProvider for LengthEmbedder {
        fn dimension(&self) -> usize {
            1
        }
        fn model_id(&self) -> &str {
            "length"
        }
        async fn embed_batch(&self, texts: &[String]) -> ohara_core::Result<Vec<Vec<f32>>> {
            self.batches.lock().unwrap().push(texts.to_vec());
            if self.broken {
                return Ok(vec![]);
            }
            Ok(texts.iter().map(|t| vec![t.len() as f32]).collect())
        }
    }

    fn texts(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[tokio::test]
    async fn cached_embedder_asks_inner_for_misses_only_and_keeps_order() {
        let inner = Arc::new(LengthEmbedder::default());
        let cached = CachedQueryEmbedder::new(inner.clone(), 10);
        cached.embed_batch(&texts(&["bb"])).await.unwrap();
        let out = cached
            .embed_batch(&texts(&["a", "bb", "ccc"]))
            .await
            .unwrap();
        assert_eq!(out, vec![vec![1.0], vec![2.0], vec![3.0]]);
        let again = cached.embed_batch(&texts(&["ccc", "a"])).await.unwrap();
        assert_eq!(again, vec![vec![3.0], vec![1.0]]);
        assert_eq!(
            *inner.batches.lock().unwrap(),
            vec![texts(&["bb"]), texts(&["a", "ccc"])],
            "hits must not reach the inner embedder"
        );
    }

    #[tokio::test]
    async fn cached_embedder_rejects_a_short_answer_and_does_not_cache_it() {
        let inner = Arc::new(LengthEmbedder {
            broken: true,
            ..Default::default()
        });
        let cached = CachedQueryEmbedder::new(inner.clone(), 10);
        for _ in 0..2 {
            assert!(cached.embed_batch(&texts(&["a"])).await.is_err());
        }
        assert_eq!(inner.batches.lock().unwrap().len(), 2, "failure not cached");
    }

    #[test]
    fn put_then_get_returns_arc_eq() {
        let cache = EmbeddingCache::new("bge-small", 10);
        let vec = Arc::new(vec![1.0_f32, 2.0, 3.0]);
        cache.put("hello world", vec.clone());
        let result = cache.get("hello world").expect("should be cached");
        assert!(Arc::ptr_eq(&result, &vec), "must return the same Arc");
    }

    #[test]
    fn miss_after_capacity_eviction() {
        // Capacity 1: inserting a second entry evicts the first.
        let cache = EmbeddingCache::new("bge-small", 1);
        let v1 = Arc::new(vec![1.0_f32]);
        let v2 = Arc::new(vec![2.0_f32]);
        cache.put("first", v1);
        cache.put("second", v2);
        assert!(
            cache.get("first").is_none(),
            "first entry must be evicted after capacity overflow"
        );
        assert!(
            cache.get("second").is_some(),
            "second entry must still be present"
        );
    }

    #[test]
    fn different_models_dont_collide() {
        // Same text, different model_id → different cache key → no collision
        // when each cache is queried independently.
        let cache_a = EmbeddingCache::new("model-a", 10);
        let cache_b = EmbeddingCache::new("model-b", 10);
        let va = Arc::new(vec![1.0_f32]);
        let vb = Arc::new(vec![2.0_f32]);
        cache_a.put("text", va.clone());
        cache_b.put("text", vb.clone());
        let ra = cache_a.get("text").expect("model-a hit");
        let rb = cache_b.get("text").expect("model-b hit");
        assert!(Arc::ptr_eq(&ra, &va));
        assert!(Arc::ptr_eq(&rb, &vb));
        assert!(
            !Arc::ptr_eq(&ra, &rb),
            "different models must not share arcs"
        );
    }

    #[test]
    fn hits_count_only_cache_hits() {
        let c = EmbeddingCache::new("m", 4);
        assert!(c.get("q").is_none());
        assert_eq!(c.hits(), 0);
        c.put("q", Arc::new(vec![1.0]));
        assert!(c.get("q").is_some());
        assert_eq!(c.hits(), 1);
    }
}
