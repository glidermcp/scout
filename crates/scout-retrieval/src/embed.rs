//! Embedding backend: pure-Rust candle BERT (`snowflake-arctic-embed-xs`),
//! loaded from a locally-provisioned model directory. The runtime is pure-Rust
//! (candle + tokenizers `fancy-regex`, gemm matmul) so it cross-compiles to
//! static musl — see adr-006. Provisioning the model (a one-time download) is
//! B4.2; here we only load from a path.
//!
//! The CPU path is the contract on all five release targets. A macOS build can
//! also compile candle's Apple Metal backend with the crate's `metal` feature;
//! see [`DevicePreference`].

use crate::{Error, Result};
use candle_core::{Device, IndexOp, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::bert::{BertModel, Config, DTYPE};
use std::path::Path;
use tokenizers::Tokenizer;

/// Which compute device the caller asks for.
///
/// [`Auto`](Self::Auto) is the default and **resolves to the CPU on every
/// platform today**, including a macOS build that carries the Metal backend.
/// That is a measurement, not an oversight: on an M1 Pro a cold build of the
/// same repository took 131.8 s on the CPU and 190.7 s on Metal. `auto` means
/// "the device that finishes first", and that is still the CPU.
///
/// [`Metal`](Self::Metal) is therefore something a user asks for, and it buys a
/// different thing: the same build spends ~30× less CPU (0.1 effective cores
/// against 6.7), so it barely touches a machine somebody is working on. See
/// `semantic-performance.md`.
///
/// Neither ever fails. An unavailable device falls back to the CPU rather than
/// refuse to load, because the embedder is on scout's start path and a tier that
/// will not load answers nothing at all. A fallback is never silent —
/// [`CandleEmbedder::device_note`] carries the reason and `server_status`
/// reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DevicePreference {
    /// The fastest device to finish a build. The CPU, on every platform today.
    #[default]
    Auto,
    /// The CPU, explicitly.
    Cpu,
    /// Apple Metal: slower to finish, far cheaper in CPU. Falls back with a
    /// reason when this build or this machine cannot provide it.
    Metal,
}

/// The device the embedder actually runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    Cpu,
    Metal,
}

impl DeviceKind {
    /// The name `server_status` and the config file both use.
    pub fn as_str(self) -> &'static str {
        match self {
            DeviceKind::Cpu => "cpu",
            DeviceKind::Metal => "metal",
        }
    }
}

/// Whether this build carries the Metal backend.
///
/// A capability query, so a caller can tell "this build cannot" from "this
/// machine would not" without matching on a fallback message. Only the
/// `darwin-arm64` release build returns true.
pub const fn metal_is_compiled_in() -> bool {
    cfg!(feature = "metal")
}

/// Map the weights onto `device` and build the BERT model there.
///
/// Split out of [`CandleEmbedder::load_on`] so the same work can be attempted
/// twice — once on the requested device, once on the CPU if that failed. On the
/// CPU the weights are mmap'd and only the pages the forward pass touches are
/// faulted in; a GPU device copies them into its own memory instead.
fn load_model(weights: &Path, config: &Config, device: &Device) -> Result<BertModel> {
    let vb = unsafe {
        VarBuilder::from_mmaped_safetensors(&[weights], DTYPE, device)
            .map_err(|e| Error::Model(format!("model.safetensors: {e}")))?
    };
    BertModel::load(vb, config).map_err(|e| Error::Model(e.to_string()))
}

/// Resolve a preference into a real candle device.
///
/// Total: it always returns a device. The second field is `Some(reason)` when
/// the caller asked for Metal and did not get it.
fn resolve_device(preference: DevicePreference) -> (Device, DeviceKind, Option<String>) {
    let cpu = || (Device::Cpu, DeviceKind::Cpu, None);
    match preference {
        // `Auto` picks the device that finishes a build first, which the
        // measurement says is the CPU everywhere — so it never probes for a GPU.
        DevicePreference::Auto | DevicePreference::Cpu => cpu(),
        DevicePreference::Metal => {
            #[cfg(feature = "metal")]
            {
                match Device::new_metal(0) {
                    Ok(device) => (device, DeviceKind::Metal, None),
                    // A machine with no Metal device, or a driver that refuses.
                    Err(e) => (
                        Device::Cpu,
                        DeviceKind::Cpu,
                        Some(format!("metal unavailable, using the cpu: {e}")),
                    ),
                }
            }
            #[cfg(not(feature = "metal"))]
            {
                (
                    Device::Cpu,
                    DeviceKind::Cpu,
                    Some(
                        "this scout build has no metal backend, using the cpu; \
                         metal needs a macOS build with the 'metal' feature"
                            .to_string(),
                    ),
                )
            }
        }
    }
}

/// Turns text into L2-normalized vectors. Documents and queries embed the same
/// way except that a query may carry an instruction prefix (arctic/bge models
/// are trained with one) — hence the two methods.
pub trait Embedder {
    fn dim(&self) -> usize;
    fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;
    fn embed_query(&self, query: &str) -> Result<Vec<f32>>;
    /// Count the exact untruncated model input, including special tokens.
    /// Implementations without a model tokenizer must override this for checked input.
    fn checked_token_count(&self, _text: &str, _query: bool) -> Result<usize> {
        Err(Error::Tokenize("token counting is unavailable".into()))
    }
    fn token_limit(&self) -> usize {
        512
    }
    /// A forward pass is indivisible. Check cancellation before and after it.
    fn embed_query_cancelled(&self, query: &str, cancel: &dyn Fn() -> bool) -> Result<Vec<f32>> {
        crate::check_cancelled(cancel)?;
        let vector = self.embed_query(query)?;
        crate::check_cancelled(cancel)?;
        Ok(vector)
    }
}

/// The query instruction `snowflake-arctic-embed` / bge models are trained with.
const ARCTIC_QUERY_PREFIX: &str = "Represent this sentence for searching relevant passages: ";

pub struct CandleEmbedder {
    model: BertModel,
    tokenizer: Tokenizer,
    count_tokenizer: Tokenizer,
    device: Device,
    device_kind: DeviceKind,
    /// Why the device is not the one the caller asked for. `None` when it is.
    device_note: Option<String>,
    dim: usize,
    token_limit: usize,
    query_prefix: String,
    /// Serializes the forward pass on a GPU device. `None` on the CPU.
    ///
    /// A candle GPU device is **not safe to drive from several threads at once**.
    /// `SemanticEngine::gather` embeds files in parallel, and every worker shares
    /// one embedder, so on Metal each worker opens a command encoder on the same
    /// command buffer. Metal does not return an error for that — it fails an
    /// internal assertion and **aborts the process**:
    ///
    /// ```text
    /// -[AGXG13XFamilyCommandBuffer blitCommandEncoderCommon:]:836:
    ///     failed assertion `A command encoder is already encoding to this command buffer'
    /// ```
    ///
    /// Observed on an M1 Pro during a cold build, which kills the whole server
    /// rather than degrading the tier. The lock is therefore a correctness
    /// requirement, not a tuning choice.
    ///
    /// It also means a GPU build embeds with **one** stream while the CPU build
    /// uses the whole worker pool, which is most of why Metal takes 45% longer.
    /// Batching the forward pass was the obvious answer and was measured: it made
    /// Metal worse, not better, and a cross-file pool cannot beat the CPU either
    /// (`semantic-performance.md`). So the single stream is what a GPU build is,
    /// and its case rests on CPU cost rather than on wall clock.
    ///
    /// **Known cost.** A query embeds through this same lock, so on a GPU build a
    /// `find target=semantic` waits behind whatever the cold build is doing. That
    /// breaks a property the CPU path guarantees: `WorkerPool::lease` never
    /// blocks and never grants zero, precisely so a query arriving during a build
    /// cannot queue behind minutes of embedding. One device cannot honour that by
    /// leasing, so a fix has to stop the build from holding the device
    /// continuously rather than drop the lock. Not attempted: it only matters
    /// during a cold build, and the tier answers lexically throughout one.
    gpu_lock: Option<std::sync::Mutex<()>>,
}

impl CandleEmbedder {
    /// Fixed production options that affect vector values and cache compatibility.
    /// Truncation length comes from the verified model configuration bytes.
    pub fn identity_options() -> String {
        format!("bert-cls-l2-no-padding-config-max-positions-v1:query-prefix:{ARCTIC_QUERY_PREFIX}")
    }

    /// Load the model onto the CPU. The four-target contract of adr-006.
    pub fn load(model_dir: &Path) -> Result<Self> {
        Self::load_on(model_dir, DevicePreference::Cpu)
    }

    /// Load `config.json`, `tokenizer.json`, and `model.safetensors` from
    /// `model_dir` onto the device `preference` selects. Weights are mmap'd
    /// (candle's `from_mmaped_safetensors`), so on the CPU only the pages the
    /// forward pass touches are faulted in. A GPU device copies them into its
    /// own memory instead, which costs one read of ~90 MB at load.
    ///
    /// The device never fails the load: see [`DevicePreference`].
    pub fn load_on(model_dir: &Path, preference: DevicePreference) -> Result<Self> {
        let model = |m: &str| -> Result<String> {
            std::fs::read_to_string(model_dir.join(m))
                .map_err(|e| Error::Model(format!("{m}: {e}")))
        };
        let config: Config = serde_json::from_str(&model("config.json")?)
            .map_err(|e| Error::Model(e.to_string()))?;
        let dim = config.hidden_size;
        let mut tokenizer = Tokenizer::from_file(model_dir.join("tokenizer.json"))
            .map_err(|e| Error::Model(format!("tokenizer.json: {e}")))?;
        // Truncate to the model's position limit (arctic-embed-xs = 512). A long
        // chunk that tokenizes past this would otherwise feed more positions
        // than BERT has and fail the forward pass — taking the whole batch down.
        tokenizer
            .with_truncation(Some(tokenizers::TruncationParams {
                max_length: config.max_position_embeddings,
                ..Default::default()
            }))
            .map_err(|e| Error::Model(format!("truncation: {e}")))?;
        // No tokenizer-side padding. `embed_pooled` passes no attention mask —
        // one unpadded sentence attends to all of itself — so any pad the
        // tokenizer added would be attended as a real token and change the
        // vector. A model whose `tokenizer.json` configures a fixed padding
        // strategy would do exactly that, silently. Measured while a batched
        // path existed: pads treated as real tokens scored 0.807 against the
        // same text embedded alone.
        tokenizer.with_padding(None);
        let mut count_tokenizer = tokenizer.clone();
        count_tokenizer
            .with_truncation(None)
            .map_err(|e| Error::Model(format!("token counting: {e}")))?;
        let (device, device_kind, mut device_note) = resolve_device(preference);
        let weights = model_dir.join("model.safetensors");

        // Selecting a device is not the same as loading onto it. `new_metal`
        // can hand back a device whose memory then cannot hold ~90 MB of
        // weights, or whose backend rejects an operation `BertModel::load`
        // performs. Failing here would leave the tier Unavailable on a machine
        // where the CPU path loads perfectly — and the tier's rule is to
        // degrade, never to fail (invariant 7).
        //
        // So a GPU failure retries once on the CPU and says so. A CPU failure
        // is a real error, exactly as before: there is nothing left to fall
        // back to, and a wrong model directory must not masquerade as a device
        // problem.
        let (device, device_kind, model) = match load_model(&weights, &config, &device) {
            Ok(model) => (device, device_kind, model),
            Err(e) if device_kind != DeviceKind::Cpu => {
                device_note = Some(format!(
                    "the model did not load on {}, using the cpu: {e}",
                    device_kind.as_str()
                ));
                let cpu = Device::Cpu;
                let model = load_model(&weights, &config, &cpu)?;
                (cpu, DeviceKind::Cpu, model)
            }
            Err(e) => return Err(e),
        };

        Ok(CandleEmbedder {
            model,
            tokenizer,
            count_tokenizer,
            device,
            device_kind,
            device_note,
            dim,
            token_limit: config.max_position_embeddings,
            query_prefix: ARCTIC_QUERY_PREFIX.to_string(),
            gpu_lock: match device_kind {
                DeviceKind::Cpu => None,
                DeviceKind::Metal => Some(std::sync::Mutex::new(())),
            },
        })
    }

    /// The device this embedder runs on.
    pub fn device_kind(&self) -> DeviceKind {
        self.device_kind
    }

    /// Why the device is not the one the caller asked for. `None` when it is.
    pub fn device_note(&self) -> Option<&str> {
        self.device_note.as_deref()
    }

    fn embed_one(&self, text: &str) -> Result<Vec<f32>> {
        self.embed_pooled(text, Pooling::Cls)
    }

    /// One forward pass, read out by `pooling`.
    ///
    /// Exists so the score-compression experiment can compare readouts on the
    /// same weights. Production embedding is [`Pooling::Cls`], which is what
    /// arctic/bge are trained for; nothing else passes `Mean` unless a
    /// measurement says it should.
    pub fn embed_pooled(&self, text: &str, pooling: Pooling) -> Result<Vec<f32>> {
        self.embed_pooled_cancelled(text, pooling, &|| false)
    }
    fn embed_pooled_cancelled(
        &self,
        text: &str,
        pooling: Pooling,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Vec<f32>> {
        crate::check_cancelled(cancel)?;
        let enc = self
            .tokenizer
            .encode(text, true)
            .map_err(|e| Error::Tokenize(e.to_string()))?;
        crate::check_cancelled(cancel)?;
        let ids = enc.get_ids();
        let embed = |e: candle_core::Error| Error::Embed(e.to_string());
        // Held for the whole tensor sequence, not only the forward call: every
        // step below encodes onto the device's command buffer. See `gpu_lock`.
        // A poisoned lock still yields the guard, because a panic in another
        // worker must not take the tier down with it (totality).
        let _gpu = if let Some(lock) = &self.gpu_lock {
            Some(loop {
                crate::check_cancelled(cancel)?;
                match lock.try_lock() {
                    Ok(guard) => break guard,
                    Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        std::thread::sleep(std::time::Duration::from_millis(1))
                    }
                }
            })
        } else {
            None
        };
        crate::check_cancelled(cancel)?;
        let token_ids = Tensor::new(ids, &self.device)
            .and_then(|t| t.unsqueeze(0))
            .map_err(embed)?;
        let type_ids = token_ids.zeros_like().map_err(embed)?;
        crate::check_cancelled(cancel)?;
        // Single unpadded sentence → no attention mask needed (attend all).
        let out = self
            .model
            .forward(&token_ids, &type_ids, None)
            .map_err(embed)?; // [1, seq, hidden]
        crate::check_cancelled(cancel)?;
        let pooled = match pooling {
            // The first token's hidden state (arctic/bge convention).
            Pooling::Cls => out.i((0, 0)).map_err(embed)?,
            // Every token's, averaged. No padding here, so this needs no mask.
            Pooling::Mean => out.i(0).and_then(|t| t.mean(0)).map_err(embed)?,
        };
        let v = pooled.to_vec1::<f32>().map_err(embed)?;
        crate::check_cancelled(cancel)?;
        Ok(l2_normalize(v))
    }

    /// A query embedded with the arctic instruction prefix, under `pooling`.
    pub fn embed_query_pooled(&self, query: &str, pooling: Pooling) -> Result<Vec<f32>> {
        self.embed_pooled(&format!("{}{query}", self.query_prefix), pooling)
    }
}

/// How a sequence of token vectors becomes one vector for the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pooling {
    /// The `[CLS]` token's hidden state — what this model was trained to use.
    Cls,
    /// The mean of every token's hidden state.
    Mean,
}

impl Embedder for CandleEmbedder {
    fn dim(&self) -> usize {
        self.dim
    }

    fn checked_token_count(&self, text: &str, query: bool) -> Result<usize> {
        let input = if query {
            format!("{}{text}", self.query_prefix)
        } else {
            text.to_owned()
        };
        self.count_tokenizer
            .encode(input, true)
            .map(|encoded| encoded.len())
            .map_err(|e| Error::Tokenize(e.to_string()))
    }

    fn token_limit(&self) -> usize {
        self.token_limit
    }

    /// One text per forward pass, on every device.
    ///
    /// **Batching was implemented and measured on both, and lost on both.** On
    /// the CPU it cost 25% of a whole build. On Metal it was worse: 512.6 s
    /// grouped in the caller's order and 377.6 s grouped by length, against
    /// 190.7 s unbatched. Padding does not explain that — a cross-file pool
    /// removes almost all of it (1.03× the unbatched work) yet its ceiling is
    /// still the unbatched time, so batching has a cost beyond the padding it
    /// adds. See `semantic-performance.md`; do not re-open without new evidence.
    fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        texts.iter().map(|t| self.embed_one(t)).collect()
    }

    fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
        self.embed_one(&format!("{}{query}", self.query_prefix))
    }
    fn embed_query_cancelled(&self, query: &str, cancel: &dyn Fn() -> bool) -> Result<Vec<f32>> {
        self.embed_pooled_cancelled(
            &format!("{}{query}", self.query_prefix),
            Pooling::Cls,
            cancel,
        )
    }
}

fn l2_normalize(mut v: Vec<f32>) -> Vec<f32> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        for x in &mut v {
            *x /= n;
        }
    }
    v
}

/// A deterministic, model-free embedder for tests and for exercising the
/// indexing path without a 90 MB download. Text → a stable pseudo-vector; not
/// semantic, but real-shaped (right dim, L2-normalized).
pub struct FakeEmbedder {
    dim: usize,
}

impl FakeEmbedder {
    pub fn new(dim: usize) -> Self {
        FakeEmbedder { dim }
    }

    fn embed_text(&self, text: &str) -> Vec<f32> {
        // Hash each token into a dimension so identical text → identical vector
        // and different text → (usually) different direction.
        let mut v = vec![0.0f32; self.dim];
        for (i, b) in text.bytes().enumerate() {
            let d = (b as usize * 31 + i) % self.dim;
            v[d] += 1.0;
        }
        if v.iter().all(|x| *x == 0.0) {
            v[0] = 1.0;
        }
        l2_normalize(v)
    }
}

impl Embedder for FakeEmbedder {
    fn checked_token_count(&self, text: &str, query: bool) -> Result<usize> {
        Ok(text.chars().count() + if query { 12 } else { 2 })
    }
    fn dim(&self) -> usize {
        self.dim
    }

    fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| self.embed_text(t)).collect())
    }

    fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
        Ok(self.embed_text(query))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_embedder_is_deterministic_and_normalized() {
        let e = FakeEmbedder::new(16);
        assert_eq!(e.dim(), 16);
        let a = e.embed_query("hello world").unwrap();
        let b = e.embed_query("hello world").unwrap();
        assert_eq!(a, b, "deterministic");
        assert_eq!(a.len(), 16);
        let norm: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5, "L2-normalized");
        let docs = e.embed_documents(&["a".into(), "b".into()]).unwrap();
        assert_eq!(docs.len(), 2);
        assert_ne!(docs[0], docs[1], "different text → different vector");
    }

    // Real candle embedder: requires a locally-provisioned arctic-embed-xs dir.
    // Gated on SCOUT_TEST_MODEL_DIR so CI (which has no model) skips it; the
    // release pack-smoke proves candle *links*, this proves it *runs*.
    #[test]
    fn the_cpu_is_always_available_and_never_explains_itself() {
        // The four-target contract of adr-006. No build, and no machine, may
        // fail to give the CPU path a device.
        let (_, kind, note) = resolve_device(DevicePreference::Cpu);
        assert_eq!(kind, DeviceKind::Cpu);
        assert_eq!(note, None, "the requested device needs no explanation");
        assert_eq!(kind.as_str(), "cpu");
    }

    #[test]
    fn auto_resolves_to_the_cpu_even_where_metal_is_available() {
        // `auto` means "the device that finishes a build first". Measured on an
        // M1 Pro over one repository: 131.8 s on the CPU, 190.7 s on Metal. So
        // auto is the CPU on every platform, including a metal build — and it
        // reports no note, because the CPU is what it chose rather than a
        // fallback from something else.
        let (_, kind, note) = resolve_device(DevicePreference::Auto);
        assert_eq!(kind, DeviceKind::Cpu, "auto is the cpu, metal build or not");
        assert_eq!(note, None, "a chosen device is not a fallback");
    }

    #[test]
    fn an_unmet_metal_request_falls_back_to_the_cpu_and_says_why() {
        // The tier loads on scout's start path, so a device it cannot provide
        // must degrade rather than fail — invariant 7, the same rule that makes
        // a missing model answer lexically instead of erroring.
        let (_, kind, note) = resolve_device(DevicePreference::Metal);
        match kind {
            DeviceKind::Metal => {
                assert!(metal_is_compiled_in(), "only a metal build can get metal");
                assert_eq!(note, None, "the request was met");
            }
            DeviceKind::Cpu => {
                let note = note.expect("an unmet request must carry its reason");
                assert!(
                    note.contains("cpu"),
                    "the note names what it fell back to: {note}"
                );
                if !metal_is_compiled_in() {
                    assert!(
                        note.contains("metal"),
                        "the note names the missing backend: {note}"
                    );
                }
            }
        }
    }

    /// A model that cannot load is still an error, on every device.
    ///
    /// The GPU path retries on the CPU when the weights fail to load there, so
    /// that memory pressure or a backend gap degrades instead of disabling the
    /// tier. That retry must not swallow a genuinely broken model: when the CPU
    /// attempt fails too, the caller has to see it. Otherwise a wrong
    /// `model-path` would look like a device problem and the tier would report
    /// something other than the truth.
    ///
    /// Requesting `Metal` here exercises the retry itself on a metal build — the
    /// GPU attempt fails, the CPU attempt fails, and the error surfaces.
    #[test]
    fn a_model_that_cannot_load_is_an_error_after_the_cpu_retry() {
        let Ok(real) = std::env::var("SCOUT_TEST_MODEL_DIR") else {
            eprintln!("skipping: set SCOUT_TEST_MODEL_DIR to an arctic-embed-xs dir");
            return;
        };
        // A directory that looks provisioned — `model_files_present` would accept
        // it — but whose weights are nonsense.
        let broken = tempfile::tempdir().unwrap();
        for name in ["config.json", "tokenizer.json"] {
            std::fs::copy(Path::new(&real).join(name), broken.path().join(name)).unwrap();
        }
        std::fs::write(broken.path().join("model.safetensors"), b"not safetensors").unwrap();

        for preference in [DevicePreference::Cpu, DevicePreference::Metal] {
            let err = CandleEmbedder::load_on(broken.path(), preference)
                .err()
                .unwrap_or_else(|| panic!("{preference:?}: a broken model must not load"));
            assert!(
                matches!(err, Error::Model(_)),
                "{preference:?}: the failure names the model, not the device: {err}"
            );
        }
    }

    #[test]
    fn checked_count_uses_untruncated_query_input_and_special_tokens() {
        let Ok(dir) = std::env::var("SCOUT_TEST_MODEL_DIR") else {
            eprintln!("skipping: set SCOUT_TEST_MODEL_DIR to an arctic-embed-xs dir");
            return;
        };
        let embedder = CandleEmbedder::load_on(Path::new(&dir), DevicePreference::Cpu).unwrap();
        let mut tokenizer = Tokenizer::from_file(Path::new(&dir).join("tokenizer.json")).unwrap();
        tokenizer.with_truncation(None).unwrap();
        let text = "word ".repeat(600);
        let document = tokenizer.encode(text.as_str(), true).unwrap().len();
        let query = tokenizer
            .encode(format!("{}{text}", embedder.query_prefix), true)
            .unwrap()
            .len();
        assert_eq!(
            embedder.checked_token_count(&text, false).unwrap(),
            document
        );
        assert_eq!(embedder.checked_token_count(&text, true).unwrap(), query);
        assert!(document > embedder.token_limit());
        assert!(query > document);
    }

    /// The equivalence gate that licenses keeping the device out of the store
    /// version: a store built on one device must stay valid on the other.
    ///
    /// **Equivalence, not identity — and the distinction is load-bearing.** The
    /// two devices do *not* produce the same bytes: over one repository the
    /// persisted stores hash to `68ace659e83a` on the CPU and `c7ae1391c6ec` on
    /// Metal, at an identical length of 3,450,953 bytes, because some int8
    /// components land one level apart. What justifies sharing a store is this
    /// cosine, which sits far inside the rounding the store already applies —
    /// removing quantization entirely moves a ranking margin by 0.0025.
    ///
    /// So do not "strengthen" this into a byte comparison. It would fail, and it
    /// would be asking the wrong question.
    ///
    /// Skipped unless this is a metal build with a provisioned model, because
    /// only then are there two devices to compare.
    #[test]
    fn metal_and_cpu_embeddings_agree_closely_enough_to_share_a_store() {
        let Ok(dir) = std::env::var("SCOUT_TEST_MODEL_DIR") else {
            eprintln!("skipping: set SCOUT_TEST_MODEL_DIR to an arctic-embed-xs dir");
            return;
        };
        if !metal_is_compiled_in() {
            eprintln!("skipping: build with --features metal to compare devices");
            return;
        }
        let metal = CandleEmbedder::load_on(Path::new(&dir), DevicePreference::Metal)
            .expect("load model on metal");
        if metal.device_kind() != DeviceKind::Metal {
            eprintln!("skipping: this machine gave no metal device");
            return;
        }
        let cpu =
            CandleEmbedder::load_on(Path::new(&dir), DevicePreference::Cpu).expect("load on cpu");

        let texts: Vec<String> = vec![
            "fn handle_request(req: Request) -> Response".into(),
            "the watcher drops the event when the gate is closed".into(),
            "SELECT id, name FROM users WHERE active = true".into(),
        ];
        let a = cpu.embed_documents(&texts).unwrap();
        let b = metal.embed_documents(&texts).unwrap();
        for (i, (x, y)) in a.iter().zip(&b).enumerate() {
            let cos: f32 = x.iter().zip(y).map(|(p, q)| p * q).sum();
            assert!(
                cos > 0.9999,
                "row {i}: cpu and metal must agree within int8 quantization, got cos {cos}"
            );
        }
        // And the query path, which carries the instruction prefix.
        let qa = cpu
            .embed_query("where do we handle incoming requests")
            .unwrap();
        let qb = metal
            .embed_query("where do we handle incoming requests")
            .unwrap();
        let cos: f32 = qa.iter().zip(&qb).map(|(p, q)| p * q).sum();
        assert!(cos > 0.9999, "query embeddings agree: cos {cos}");
    }

    /// Many threads, one embedder — the shape `SemanticEngine::gather` uses.
    ///
    /// This is a **process-abort** regression, not an assertion one. Without the
    /// GPU lock, Metal fails an internal assertion and kills the process, so a
    /// regression here shows up as a test binary that dies rather than a test
    /// that fails. On an M1 Pro the crash needed only a few dozen files.
    ///
    /// **It must run on Metal, and it asserts that it did.** `Auto` resolves to
    /// the CPU on every platform, where `gpu_lock` is `None` and no command
    /// encoder is ever opened — so an `Auto` version of this test passes even
    /// with the lock deleted, which is to say it guards nothing. Asking for
    /// `Metal` and checking the resolved device is what keeps the guard real.
    #[test]
    fn one_embedder_survives_every_worker_using_it_at_once() {
        let Ok(dir) = std::env::var("SCOUT_TEST_MODEL_DIR") else {
            eprintln!("skipping: set SCOUT_TEST_MODEL_DIR to an arctic-embed-xs dir");
            return;
        };
        if !metal_is_compiled_in() {
            eprintln!("skipping: build with --features metal to exercise the gpu lock");
            return;
        }
        let embedder =
            CandleEmbedder::load_on(Path::new(&dir), DevicePreference::Metal).expect("load model");
        if embedder.device_kind() != DeviceKind::Metal {
            eprintln!(
                "skipping: this machine gave no metal device ({})",
                embedder.device_note().unwrap_or("no reason given")
            );
            return;
        }
        assert!(
            embedder.gpu_lock.is_some(),
            "a metal embedder must hold the serialization lock this test exists to guard"
        );
        let texts: Vec<String> = (0..8)
            .map(|i| format!("fn handler_{i}(req: Request) -> Response {{ render({i}) }}"))
            .collect();
        let first = embedder.embed_documents(&texts[..1]).unwrap();

        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..4 {
                        embedder
                            .embed_documents(&texts)
                            .expect("a concurrent embed must not fail");
                    }
                });
            }
        });

        // Serialization must not change the arithmetic.
        let again = embedder.embed_documents(&texts[..1]).unwrap();
        let cos: f32 = first[0].iter().zip(&again[0]).map(|(a, b)| a * b).sum();
        assert!(
            cos > 0.9999,
            "concurrency does not perturb the vector: {cos}"
        );
    }

    #[test]
    fn candle_embedder_runs_when_a_model_is_present() {
        let Ok(dir) = std::env::var("SCOUT_TEST_MODEL_DIR") else {
            eprintln!("skipping: set SCOUT_TEST_MODEL_DIR to an arctic-embed-xs dir");
            return;
        };
        let e = CandleEmbedder::load(Path::new(&dir)).expect("load model");
        assert_eq!(e.dim(), 384);
        let code = e
            .embed_documents(&["fn handle_request(req: Request) -> Response".into()])
            .unwrap();
        assert_eq!(code[0].len(), 384);
        let n: f32 = code[0].iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((n - 1.0).abs() < 1e-4, "normalized");

        // A related query is closer than an unrelated one.
        let q = e
            .embed_query("where do we handle incoming requests")
            .unwrap();
        let unrelated = e
            .embed_documents(&["fn hash_password(pw: &str)".into()])
            .unwrap();
        let cos = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>();
        assert!(
            cos(&q, &code[0]) > cos(&q, &unrelated[0]),
            "related code ranks above unrelated"
        );

        // A chunk that tokenizes past the model's 512-position limit must
        // truncate, not overflow BERT and error the whole batch.
        let long = "fn do_thing() { compute(); }\n".repeat(2000);
        let v = e
            .embed_documents(&[long])
            .expect("a very long input truncates rather than erroring");
        assert_eq!(v[0].len(), 384);
    }
}
