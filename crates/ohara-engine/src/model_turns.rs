//! Lets indexing and search reranking take turns on the CPU.
//!
//! Each ONNX model session runs on every core. When an indexing batch and a
//! rerank run at once they fight over those cores, and the rerank takes
//! about four times as long. Here they share one lock instead: indexing
//! takes it per embedding batch and a search per rerank. The lock is fair
//! and index workers queue for it one at a time, so a search waits for at
//! most the running batch and the searches ahead of it, and indexing still
//! gets a batch in between searches.

use async_trait::async_trait;
use ohara_core::embed::{EmbeddingProvider, RerankProvider};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// Longest a search waits for its turn. After that it reranks alongside the
/// running batch, so a stuck or very large batch cannot hold searches up.
const MAX_SEARCH_WAIT: Duration = Duration::from_secs(3);

/// Wrap `embedder` (for indexing only) and `reranker` so they take turns.
pub(crate) fn take_turns(
    embedder: Arc<dyn EmbeddingProvider>,
    reranker: Arc<dyn RerankProvider>,
) -> (Arc<dyn EmbeddingProvider>, Arc<dyn RerankProvider>) {
    let turn = Arc::new(Mutex::new(()));
    let embedder = Arc::new(IndexingEmbedder {
        inner: embedder,
        workers: Mutex::new(()),
        turn: turn.clone(),
    });
    let reranker = Arc::new(SearchReranker {
        inner: reranker,
        turn,
    });
    (embedder, reranker)
}

/// Embeds one batch per turn.
struct IndexingEmbedder {
    inner: Arc<dyn EmbeddingProvider>,
    /// Held while queueing for `turn` and embedding. Without it every index
    /// worker could have a batch queued ahead of a search.
    workers: Mutex<()>,
    turn: Arc<Mutex<()>>,
}

#[async_trait]
impl EmbeddingProvider for IndexingEmbedder {
    fn dimension(&self) -> usize {
        self.inner.dimension()
    }

    fn model_id(&self) -> &str {
        self.inner.model_id()
    }

    async fn embed_batch(&self, texts: &[String]) -> ohara_core::Result<Vec<Vec<f32>>> {
        let _worker = self.workers.lock().await;
        let _turn = self.turn.lock().await;
        self.inner.embed_batch(texts).await
    }
}

/// Reranks one candidate pool per turn.
struct SearchReranker {
    inner: Arc<dyn RerankProvider>,
    turn: Arc<Mutex<()>>,
}

#[async_trait]
impl RerankProvider for SearchReranker {
    async fn rerank(&self, query: &str, candidates: &[&str]) -> ohara_core::Result<Vec<f32>> {
        let turn = self.turn.lock();
        tokio::pin!(turn);
        if let Ok(_turn) = tokio::time::timeout(MAX_SEARCH_WAIT, &mut turn).await {
            return self.inner.rerank(query, candidates).await;
        }
        // Start late rather than never, but keep the place in the queue so
        // the *next* indexing batch waits for this rerank.
        let scores = self.inner.rerank(query, candidates);
        tokio::pin!(scores);
        tokio::select! {
            scores = &mut scores => scores,
            _turn = &mut turn => scores.await,
        }
    }

    async fn unload_if_idle(&self, idle: Duration) -> bool {
        self.inner.unload_if_idle(idle).await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex as StdMutex;

    /// Both models at once: logs when each call starts and ends, and how
    /// long it takes is set per kind.
    struct FakeModels {
        log: StdMutex<Vec<&'static str>>,
        embed_for: Duration,
        rerank_for: Duration,
        unloaded: AtomicBool,
    }

    impl FakeModels {
        fn new(embed_ms: u64, rerank_ms: u64) -> Arc<Self> {
            Arc::new(Self {
                log: StdMutex::default(),
                embed_for: Duration::from_millis(embed_ms),
                rerank_for: Duration::from_millis(rerank_ms),
                unloaded: AtomicBool::new(false),
            })
        }

        fn log(&self, entry: &'static str) {
            self.log.lock().unwrap().push(entry);
        }

        fn entries(&self) -> Vec<&'static str> {
            self.log.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl EmbeddingProvider for FakeModels {
        fn dimension(&self) -> usize {
            1
        }
        fn model_id(&self) -> &str {
            "fake"
        }
        async fn embed_batch(&self, texts: &[String]) -> ohara_core::Result<Vec<Vec<f32>>> {
            self.log("embed+");
            tokio::time::sleep(self.embed_for).await;
            self.log("embed-");
            Ok(texts.iter().map(|_| vec![0.0]).collect())
        }
    }

    #[async_trait]
    impl RerankProvider for FakeModels {
        async fn rerank(&self, _: &str, candidates: &[&str]) -> ohara_core::Result<Vec<f32>> {
            self.log("rerank+");
            tokio::time::sleep(self.rerank_for).await;
            self.log("rerank-");
            Ok(vec![0.0; candidates.len()])
        }
        async fn unload_if_idle(&self, _: Duration) -> bool {
            self.unloaded.store(true, Ordering::SeqCst);
            true
        }
    }

    /// Index `batches` batches back to back and, 10 ms in, run one search.
    async fn index_and_search(models: &Arc<FakeModels>, batches: usize) {
        let (embedder, reranker) = take_turns(models.clone(), models.clone());
        let indexing = async {
            for _ in 0..batches {
                embedder.embed_batch(&["text".into()]).await.unwrap();
            }
        };
        let search = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            reranker.rerank("query", &["a", "b"]).await.unwrap()
        };
        let ((), scores) = tokio::join!(indexing, search);
        assert_eq!(scores.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_search_goes_after_the_running_batch_and_before_the_next() {
        let models = FakeModels::new(100, 100);
        index_and_search(&models, 3).await;
        assert_eq!(
            models.entries(),
            ["embed+", "embed-", "rerank+", "rerank-", "embed+", "embed-", "embed+", "embed-"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_search_waits_for_one_batch_however_many_workers_are_queued() {
        let models = FakeModels::new(100, 100);
        let (embedder, reranker) = take_turns(models.clone(), models.clone());
        let texts = ["text".to_string()];
        let worker = || async { embedder.embed_batch(&texts).await.unwrap() };
        let workers = async { tokio::join!(worker(), worker(), worker(), worker()) };
        let search = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            reranker.rerank("query", &["a"]).await.unwrap();
        };
        tokio::join!(workers, search);
        assert_eq!(
            models.entries()[..4],
            ["embed+", "embed-", "rerank+", "rerank-"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_search_stops_waiting_for_an_overlong_batch_but_holds_back_the_next() {
        let models = FakeModels::new(4_000, 5_000);
        index_and_search(&models, 2).await;
        assert_eq!(
            models.entries(),
            ["embed+", "rerank+", "embed-", "rerank-", "embed+", "embed-"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn indexing_gets_a_batch_in_between_queued_searches() {
        let models = FakeModels::new(100, 100);
        let (embedder, reranker) = take_turns(models.clone(), models.clone());
        let searches = async {
            for _ in 0..3 {
                reranker.rerank("query", &["a"]).await.unwrap();
            }
        };
        let texts = ["text".to_string()];
        let indexing = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            embedder.embed_batch(&texts).await.unwrap();
        };
        tokio::join!(searches, indexing);
        assert_eq!(
            models.entries()[..4],
            ["rerank+", "rerank-", "embed+", "embed-"]
        );
    }

    #[tokio::test]
    async fn idle_unload_and_model_facts_reach_the_wrapped_models() {
        let models = FakeModels::new(0, 0);
        let (embedder, reranker) = take_turns(models.clone(), models.clone());
        assert_eq!((embedder.model_id(), embedder.dimension()), ("fake", 1));
        assert!(reranker.unload_if_idle(Duration::ZERO).await);
        assert!(models.unloaded.load(Ordering::SeqCst));
    }
}
