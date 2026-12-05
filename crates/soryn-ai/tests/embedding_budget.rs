//! D2.5 acceptance: the embedding-budget scheduling contract, run
//! identically against every embedding backend SORYN can assemble —
//! the deterministic stub (always compiled) and the ONNX encoder
//! (feature `embeddings`, with an absent model dir, which is exactly
//! the degradation case CI must stay able to exercise).
//!
//! The contract (same asserts for every backend):
//! 1. a call under foreground load defers typed and never reaches the
//!    backend;
//! 2. a call with a spent budget defers typed and never reaches the
//!    backend;
//! 3. an idle call with budget left runs to the inner backend and
//!    surfaces the inner result (or the inner backend's own typed
//!    unavailability) — the scheduler steps aside.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use soryn_ai::backend::{BackendInfo, BackendStatus, EmbeddingBackend};
use soryn_ai::budget::{EmbeddingBudget, EmbeddingBudgetConfig};
use soryn_ai::capability::assemble_embedding_backend;
use soryn_ai::config::ModelDirs;
use soryn_ai::{AiError, BudgetedEmbeddingBackend, StubEmbeddingBackend};

#[cfg(feature = "embeddings")]
use soryn_ai::OnnxEmbeddingBackend;

/// Counts how far a call got before the budget stopped it.
#[derive(Clone)]
struct CountingBackend {
    inner: Arc<dyn EmbeddingBackend>,
    calls: Arc<AtomicUsize>,
}

impl CountingBackend {
    fn new(inner: Arc<dyn EmbeddingBackend>) -> (Self, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                inner,
                calls: Arc::clone(&calls),
            },
            calls,
        )
    }
}

impl EmbeddingBackend for CountingBackend {
    fn info(&self) -> BackendInfo {
        self.inner.info()
    }

    fn status(&self) -> BackendStatus {
        self.inner.status()
    }

    fn dimensions(&self) -> Result<usize, AiError> {
        self.inner.dimensions()
    }

    fn embed(&self, text: &str) -> Result<Vec<f32>, AiError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.embed(text)
    }
}

/// One contract suite: a budgeted backend plus the handle to its
/// budget, and what the inner backend is expected to answer when the
/// scheduler lets a call through.
struct Suite {
    name: &'static str,
    budget: EmbeddingBudget,
    backend: Arc<dyn EmbeddingBackend>,
    calls: Arc<AtomicUsize>,
    inner_ready: bool,
}

/// The stub with a real (placeholder) model file: the ready case.
fn stub_suite() -> Suite {
    let model_path = std::env::temp_dir().join(format!(
        "soryn-budget-contract-stub-{}.onnx",
        std::process::id()
    ));
    std::fs::write(&model_path, b"placeholder").expect("write stub model");
    let inner: Arc<dyn EmbeddingBackend> = Arc::new(StubEmbeddingBackend::new(model_path));
    let budget = EmbeddingBudget::new(EmbeddingBudgetConfig::default());
    let (counted, calls) = CountingBackend::new(inner);
    Suite {
        name: "stub",
        budget: budget.clone(),
        backend: Arc::new(BudgetedEmbeddingBackend::new(counted, budget)),
        calls,
        inner_ready: true,
    }
}

/// The ONNX encoder with a model directory that does not exist: the
/// unavailable case. The scheduler must still gate in front of it —
/// a deferral is the scheduler's typed pause, never the backend's.
#[cfg(feature = "embeddings")]
fn onnx_suite() -> Suite {
    let inner: Arc<dyn EmbeddingBackend> =
        Arc::new(OnnxEmbeddingBackend::new("/definitely/not/a/model/dir"));
    let budget = EmbeddingBudget::new(EmbeddingBudgetConfig::default());
    let (counted, calls) = CountingBackend::new(inner);
    Suite {
        name: "onnx",
        budget: budget.clone(),
        backend: Arc::new(BudgetedEmbeddingBackend::new(counted, budget)),
        calls,
        inner_ready: false,
    }
}

fn suites() -> Vec<Suite> {
    // `mut` is only exercised when the `embeddings` feature adds the
    // ONNX suite below; the default build compiles it out.
    #[allow(unused_mut)]
    let mut all = vec![stub_suite()];
    #[cfg(feature = "embeddings")]
    all.push(onnx_suite());
    all
}

fn run_contract(suite: &Suite) {
    // 1. Foreground load defers typed, before the backend is touched —
    //    regardless of whether the backend could serve at all.
    {
        let guard = suite.budget.foreground_guard();
        let err = suite.backend.embed("hello").expect_err("defer");
        assert!(
            matches!(err, AiError::EmbeddingDeferred(ref msg) if msg.contains("foreground")),
            "[{}] typed foreground deferral, got {err:?}",
            suite.name
        );
        assert_eq!(
            suite.calls.load(Ordering::SeqCst),
            0,
            "[{}] deferred call never reached the backend",
            suite.name
        );
        drop(guard);
    }

    // 2. A spent budget defers typed, also without touching the backend.
    {
        let spent = EmbeddingBudget::new(EmbeddingBudgetConfig {
            max_cpu_minutes_per_hour: 0.0,
            ..EmbeddingBudgetConfig::default()
        });
        let (counted, _calls) = CountingBackend::new(suite.backend.clone());
        let err = BudgetedEmbeddingBackend::new(counted, spent)
            .embed("hello")
            .expect_err("defer");
        assert!(
            matches!(err, AiError::EmbeddingDeferred(ref msg) if msg.contains("budget")),
            "[{}] typed budget deferral, got {err:?}",
            suite.name
        );
    }

    // 3. Idle with budget left: the scheduler steps aside and the inner
    //    backend's own contract surfaces (an answer when ready, its
    //    typed unavailability when not).
    let result = suite.backend.embed("hello");
    assert_eq!(
        suite.calls.load(Ordering::SeqCst),
        1,
        "[{}] the admitted call reached the backend",
        suite.name
    );
    if suite.inner_ready {
        let vector = result.expect("[{}] embeds when idle");
        assert_eq!(vector.len(), 64, "[{}] stub vector width", suite.name);
    } else {
        assert!(
            matches!(result, Err(AiError::BackendUnavailable(_))),
            "[{}] inner unavailability passes through typed, got {result:?}",
            suite.name
        );
    }
}

#[test]
fn both_embedding_backends_honor_the_scheduling_contract() {
    for suite in suites() {
        run_contract(&suite);
    }
}

/// Yield-when-busy, resume-when-idle at the assembly seam: a backend
/// straight out of `assemble_embedding_backend` defers under a
/// foreground guard and answers (typed) once idle — the wiring holds
/// whatever concrete backend the build picked.
#[test]
fn assembled_backend_yields_under_foreground_load_and_resumes() {
    let budget = EmbeddingBudget::new(EmbeddingBudgetConfig::default());
    let dirs = ModelDirs {
        embedding: Some(std::path::PathBuf::from("/definitely/not/a/model/dir")),
        ..ModelDirs::default()
    };
    let backend = assemble_embedding_backend(&dirs, &budget);

    let guard = budget.foreground_guard();
    let err = backend.embed("hello").expect_err("defer while foreground");
    assert!(
        matches!(err, AiError::EmbeddingDeferred(ref msg) if msg.contains("foreground")),
        "typed foreground deferral at the assembly seam, got {err:?}"
    );
    drop(guard);

    // Whatever concrete backend assembly chose, it cannot load a model
    // from a nonexistent dir — its own typed unavailability is the
    // proof the scheduler let the call through.
    let err = backend.embed("hello").expect_err("model dir is absent");
    assert!(
        matches!(err, AiError::BackendUnavailable(_)),
        "inner typed error passes through, got {err:?}"
    );
}

/// Under sustained foreground load, background embedding makes no
/// progress at all; once the shell goes idle, the queue drains in
/// order.
#[test]
fn background_tasks_pause_under_load_and_finish_when_idle() {
    struct RecordingBackend {
        seen: Arc<Mutex<Vec<String>>>,
    }
    impl EmbeddingBackend for RecordingBackend {
        fn info(&self) -> BackendInfo {
            BackendInfo {
                name: "recording",
                runtime: "test",
                model: String::new(),
            }
        }
        fn status(&self) -> BackendStatus {
            BackendStatus::Ready
        }
        fn dimensions(&self) -> Result<usize, AiError> {
            Ok(4)
        }
        fn embed(&self, text: &str) -> Result<Vec<f32>, AiError> {
            self.seen.lock().unwrap().push(text.to_owned());
            Ok(vec![0.0; 4])
        }
    }

    let budget = EmbeddingBudget::new(EmbeddingBudgetConfig::default());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let backend = BudgetedEmbeddingBackend::new(
        RecordingBackend {
            seen: Arc::clone(&seen),
        },
        budget.clone(),
    );

    // Simulated foreground load: while the guard is held, the indexing
    // queue makes no progress at all — every attempt defers typed, and
    // the backend records nothing.
    let queue = ["doc one", "doc two", "doc three"];
    let guard = budget.foreground_guard();
    for doc in queue {
        match backend.embed(doc) {
            Err(AiError::EmbeddingDeferred(_)) => {}
            other => panic!("expected a deferral under load, got {other:?}"),
        }
    }
    assert!(
        seen.lock().unwrap().is_empty(),
        "no doc was embedded while the shell was busy"
    );

    // The shell goes idle: the queue drains immediately, in order.
    drop(guard);
    for doc in queue {
        backend.embed(doc).expect("resumes when idle");
    }
    assert_eq!(
        *seen.lock().unwrap(),
        queue.to_vec(),
        "every doc embedded once the load cleared"
    );
}
