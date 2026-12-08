//! Standalone / distributed manifest generation.
//!
//! Reuses the application's own manifest types and argv builders so the
//! generated manifests are exactly the ones the app validates at startup
//! (`validate_dspark_binding`, deployment compatibility).

use crate::util;
use anyhow::{Context, Result};
use siderostat::cluster::{
    DEPLOYMENT_MANIFEST_SCHEMA_VERSION, DistributedManifest, StandaloneManifest, argv_sha256,
    build_distributed_worker_command, build_standalone_command,
};
use siderostat::config::ModeAwareConfig;
use std::path::Path;

pub const DIGEST_CACHE_FILE_NAME: &str = "digest-cache.json";

#[cfg(test)]
mod standalone_only_tests {
    use super::*;
    use std::fs;

    struct Fixture {
        root: std::path::PathBuf,
        config: ModeAwareConfig,
    }

    impl Fixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("siderostat-manifest-{}", uuid_for_test()));
            fs::create_dir_all(&root).unwrap();
            let root = fs::canonicalize(root).unwrap();
            let mut config =
                ModeAwareConfig::parse(include_str!("../../siderostat.example.toml")).unwrap();
            config.ds4.binary = root.join("ds4-server");
            config.ds4.working_directory = root.clone();
            config.ds4.standalone.binary = Some(root.join("qwen4-server"));
            config.ds4.standalone.working_directory = Some(root.clone());
            config.ds4.standalone.model = root.join("model.gguf");
            config.ds4.standalone.model_manifest = root.join("active-standalone.json");
            config.ds4.distributed.model_manifest = root.join("distributed.json");
            config.ds4.dspark = Default::default();
            config.ds4.standalone.quantization = siderostat::config::Quantization::Q4;
            config.ds4.standalone.residency = siderostat::config::Residency::Resident;
            fs::write(&config.ds4.binary, b"binary").unwrap();
            fs::write(
                config.ds4.standalone.binary.as_ref().unwrap(),
                b"standalone binary",
            )
            .unwrap();
            fs::write(&config.ds4.standalone.model, b"model").unwrap();
            fs::write(&config.ds4.standalone.model_manifest, b"active-standalone").unwrap();
            fs::write(
                &config.ds4.distributed.model_manifest,
                b"active-distributed",
            )
            .unwrap();
            Self { root, config }
        }
    }

    fn uuid_for_test() -> String {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        format!(
            "{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn standalone_only_writes_verified_identity_and_keeps_active_manifests() {
        let fixture = Fixture::new();
        let output = fixture.root.join("new-standalone.json");
        write_standalone_only(&fixture.config, &output).unwrap();
        let manifest: StandaloneManifest =
            serde_json::from_slice(&fs::read(output).unwrap()).unwrap();
        assert_eq!(
            manifest.ds4_binary_sha256,
            util::sha256_hex(fixture.config.ds4.standalone.binary.as_ref().unwrap()).unwrap()
        );
        assert_eq!(
            manifest.model_sha256,
            util::sha256_hex(&fixture.config.ds4.standalone.model).unwrap()
        );
        let command = build_standalone_command(&fixture.config.ds4).unwrap();
        assert_eq!(
            manifest.argv_profile_sha256,
            util::hex(&argv_sha256(command.executable.as_os_str(), &command.argv))
        );
        assert_eq!(
            manifest.quantization,
            fixture.config.ds4.standalone.quantization.name()
        );
        assert_eq!(manifest.quantization, "q4");
        assert_eq!(
            fs::read(&fixture.config.ds4.standalone.model_manifest).unwrap(),
            b"active-standalone"
        );
        assert_eq!(
            fs::read(&fixture.config.ds4.distributed.model_manifest).unwrap(),
            b"active-distributed"
        );
    }

    #[test]
    fn standalone_only_rejects_inputs_changed_after_their_hash_completed() {
        let fixture = Fixture::new();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let path = &fixture.config.ds4.binary;
        let fingerprint = runtime
            .block_on(siderostat::cluster::fingerprint_file(path))
            .unwrap();
        fs::write(path, b"replaced binary after fingerprint").unwrap();
        assert!(
            runtime
                .block_on(ensure_fingerprints_fresh(&[(path.as_path(), &fingerprint)]))
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn standalone_only_resolves_output_parent_before_generation() {
        let fixture = Fixture::new();
        let alias = fixture.root.join("alias");
        std::os::unix::fs::symlink(&fixture.root, &alias).unwrap();
        assert_eq!(
            resolve_new_output(&alias.join("new.json")).unwrap(),
            fixture.root.join("new.json")
        );
        assert!(resolve_new_output(&fixture.root.join("missing/new.json")).is_err());
    }

    #[test]
    fn standalone_only_refuses_existing_outputs_and_failed_inputs_leave_no_output() {
        let fixture = Fixture::new();
        assert!(
            write_standalone_only(
                &fixture.config,
                &fixture.config.ds4.distributed.model_manifest
            )
            .is_err()
        );
        assert_eq!(
            fs::read(&fixture.config.ds4.distributed.model_manifest).unwrap(),
            b"active-distributed"
        );
        fs::remove_file(&fixture.config.ds4.standalone.model).unwrap();
        let output = fixture.root.join("new.json");
        assert!(write_standalone_only(&fixture.config, &output).is_err());
        assert!(!output.exists());
    }
}

fn build_standalone_manifest(
    config: &ModeAwareConfig,
    ds4_digest: String,
    standalone_model_digest: String,
    dspark_digest: String,
    dspark_size: u64,
) -> Result<StandaloneManifest> {
    let standalone_command = build_standalone_command(&config.ds4)
        .map_err(|error| anyhow::anyhow!("build standalone command: {error}"))?;
    let standalone_argv_profile = util::hex(&argv_sha256(
        standalone_command.executable.as_os_str(),
        &standalone_command.argv,
    ));

    let dspark_enabled = config.ds4.dspark.enabled;
    let standalone = StandaloneManifest {
        schema_version: DEPLOYMENT_MANIFEST_SCHEMA_VERSION,
        profile: "standalone".into(),
        profile_id: config.ds4.standalone.profile_id.clone(),
        ds4_binary_sha256: ds4_digest.clone(),
        model_sha256: standalone_model_digest,
        checkpoint: config.ds4.standalone.checkpoint.clone(),
        quantization: config.ds4.standalone.quantization.name().to_string(),
        residency: config.ds4.standalone.residency.name().to_string(),
        context_size: config.ds4.standalone.context_size as u64,
        argv_profile_sha256: standalone_argv_profile,
        speculative_support: Some(if dspark_enabled {
            "dspark".into()
        } else {
            "none".into()
        }),
        dspark_enabled,
        dspark_support_sha256: if dspark_enabled {
            Some(dspark_digest)
        } else {
            None
        },
        dspark_support_size: if dspark_enabled {
            Some(dspark_size)
        } else {
            None
        },
        dspark_confidence: config.ds4.dspark.confidence,
        dspark_strict: config.ds4.dspark.strict,
    };
    standalone
        .validate()
        .context("standalone manifest validation failed")?;
    Ok(standalone)
}

#[derive(clap::Args)]
pub struct StandaloneManifestArgs {
    /// Candidate config; its current manifest paths must still exist for validation.
    #[arg(long)]
    pub config: std::path::PathBuf,
    /// New manifest path. Existing files are never overwritten.
    #[arg(long)]
    pub output: std::path::PathBuf,
}

pub fn standalone_manifest(args: &StandaloneManifestArgs) -> Result<()> {
    let mut config = ModeAwareConfig::parse(&std::fs::read_to_string(&args.config)?)?;
    config.expand_paths()?;
    config.validate()?;
    write_standalone_only(&config, &args.output)
}

/// Prepare a new standalone identity without hashing or changing the distributed deployment.
/// The operator points the candidate config to this output only after successful generation.
fn write_standalone_only(config: &ModeAwareConfig, output: &Path) -> Result<()> {
    let output = resolve_new_output(output)?;
    let executable = build_standalone_command(&config.ds4)?.executable;
    let runtime = tokio::runtime::Runtime::new()?;
    let (binary, model, support) = runtime.block_on(async {
        use siderostat::cluster::fingerprint_file;
        util::tracing_log(
            "hashing standalone binary and model; distributed deployment is untouched",
        );
        let binary = fingerprint_file(&executable).await?;
        let model = fingerprint_file(&config.ds4.standalone.model).await?;
        let support = if config.ds4.dspark.enabled {
            Some(
                fingerprint_file(
                    config
                        .ds4
                        .dspark
                        .support_model
                        .as_deref()
                        .context("DSpark enabled but no support model")?,
                )
                .await?,
            )
        } else {
            None
        };
        anyhow::Ok((binary, model, support))
    })?;
    let (support_digest, support_size) = support
        .as_ref()
        .map(|f| (f.sha256.clone(), f.size))
        .unwrap_or_default();
    let manifest = build_standalone_manifest(
        config,
        binary.sha256.clone(),
        model.sha256.clone(),
        support_digest,
        support_size,
    )?;
    let bytes = serde_json::to_vec_pretty(&manifest)?;
    let mut inputs = vec![
        (executable.as_path(), &binary),
        (config.ds4.standalone.model.as_path(), &model),
    ];
    if let Some(fingerprint) = support.as_ref() {
        inputs.push((
            config
                .ds4
                .dspark
                .support_model
                .as_deref()
                .context("missing support path")?,
            fingerprint,
        ));
    }
    runtime.block_on(ensure_fingerprints_fresh(&inputs))?;
    publish_new_manifest(&output, &bytes)?;
    util::tracing_log(&format!(
        "wrote new standalone manifest -> {}",
        output.display()
    ));
    Ok(())
}

fn resolve_new_output(output: &Path) -> Result<std::path::PathBuf> {
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let output = std::fs::canonicalize(parent)?
        .join(output.file_name().context("output needs a file name")?);
    match std::fs::symlink_metadata(&output) {
        Ok(_) => anyhow::bail!("output already exists: {}", output.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(output),
        Err(error) => Err(error.into()),
    }
}

async fn ensure_fingerprints_fresh(
    inputs: &[(&Path, &siderostat::cluster::FileFingerprint)],
) -> Result<()> {
    for (path, fingerprint) in inputs {
        anyhow::ensure!(
            !fingerprint.is_stale(path).await?,
            "input changed after fingerprinting: {}",
            path.display()
        );
    }
    Ok(())
}

fn publish_new_manifest(output: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let temp = parent.join(format!(
        ".standalone-manifest-{}-{nonce}.tmp",
        std::process::id()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        // Linking publishes a complete file atomically and fails if output already exists.
        std::fs::hard_link(&temp, output).context("publish new manifest without overwriting")?;
        Ok(())
    })();
    drop(file);
    let _ = std::fs::remove_file(&temp);
    result
}

/// Compute the digest inputs from the (already expanded) config and write both
/// manifests to the paths referenced by the config.
pub fn generate(
    config: &ModeAwareConfig,
    ds4_source_commit: Option<&str>,
    approved: &[String],
) -> Result<()> {
    // Digest cache lives beside the distributed manifest so re-installs skip re-reading
    // the (multi-GB) model files when their metadata is unchanged.
    let cache_path = config
        .ds4
        .distributed
        .model_manifest
        .parent()
        .context("distributed model_manifest has no parent directory")?
        .join(DIGEST_CACHE_FILE_NAME);
    let mut digest_cache = util::load_digest_cache(&cache_path);

    let ds4_digest = util::sha256_cached(
        &config.ds4.binary,
        "ds4 binary",
        "ds4-binary",
        &mut digest_cache,
    )?
    .0;
    let standalone_executable = build_standalone_command(&config.ds4)?.executable;
    let standalone_binary_digest = if standalone_executable == config.ds4.binary {
        ds4_digest.clone()
    } else {
        util::sha256_cached(
            &standalone_executable,
            "standalone binary",
            "standalone-binary",
            &mut digest_cache,
        )?
        .0
    };

    // Standalone manifest.
    let standalone_model_digest = model_digest(
        &config.ds4.standalone.model,
        "standalone model",
        "standalone-model",
        &mut digest_cache,
    )?;
    let dspark_enabled = config.ds4.dspark.enabled;
    let (dspark_digest, dspark_size) = if dspark_enabled {
        let support = config
            .ds4
            .dspark
            .support_model
            .as_ref()
            .context("DSpark enabled but no support model in config")?;
        (
            model_digest(
                support,
                "dspark support model",
                "dspark-support",
                &mut digest_cache,
            )?,
            util::file_size(support)?,
        )
    } else {
        (String::new(), 0)
    };

    let standalone = build_standalone_manifest(
        config,
        standalone_binary_digest,
        standalone_model_digest,
        dspark_digest,
        dspark_size,
    )?;
    let standalone_json = serde_json::to_string_pretty(&standalone)?;
    util::write(
        &config.ds4.standalone.model_manifest,
        standalone_json.as_bytes(),
    )
    .context("write standalone manifest")?;
    util::tracing_log(&format!(
        "wrote standalone manifest -> {}",
        config.ds4.standalone.model_manifest.display()
    ));

    // Distributed manifest. The worker command argv is used for the recorded
    // argv profile; topology and quantization are recorded independently.
    let distributed_digest = model_digest(
        &config.ds4.distributed.model,
        "distributed model",
        "mxfp4-model",
        &mut digest_cache,
    )?;
    let distributed_size = util::file_size(&config.ds4.distributed.model)?;
    if config.ds4.distributed.topology == siderostat::config::DistributedTopology::TensorParallel {
        let path = config
            .ds4
            .distributed
            .capability_manifest
            .as_ref()
            .context("TP capability_manifest is required")?;
        let cap: siderostat::cluster::Ds4CapabilityManifest =
            serde_json::from_slice(&std::fs::read(path)?)?;
        if let Some(source) = ds4_source_commit {
            anyhow::ensure!(
                source == cap.source_commit,
                "TP source differs from capability"
            );
        }
        let deployment = siderostat::cluster::RuntimeDeployment::from_tp_capability(
            config,
            &cap,
            distributed_digest,
            distributed_size,
        )?;
        util::write(
            &config.ds4.distributed.model_manifest,
            &serde_json::to_vec_pretty(deployment.tp().context("TP deployment missing")?)?,
        )?;
        util::save_digest_cache(&cache_path, &digest_cache)?;
        return Ok(());
    }
    let worker_command = build_distributed_worker_command(
        &config.ds4,
        config.cluster.coordinator_address,
        config.cluster.ds4_distributed_port,
    )
    .map_err(|error| anyhow::anyhow!("build distributed worker command: {error}"))?;
    let distributed_argv_profile = util::hex(&argv_sha256(
        worker_command.executable.as_os_str(),
        &worker_command.argv,
    ));

    let compatible = resolve_compatible_digests(&ds4_digest, approved)?;
    let source_commit = resolve_source_commit(ds4_source_commit)?;

    let distributed = DistributedManifest {
        schema_version: DEPLOYMENT_MANIFEST_SCHEMA_VERSION,
        profile: "distributed-layer-parallel".into(),
        ds4_binary_sha256: ds4_digest,
        compatible_ds4_binary_sha256: compatible,
        ds4_source_commit: source_commit,
        model_sha256: distributed_digest,
        model_size: distributed_size,
        checkpoint: config.ds4.distributed.checkpoint.clone(),
        model_family: "DeepSeek V4 Flash".into(),
        quantization: config.ds4.distributed.quantization.name().into(),
        topology: config.ds4.distributed.topology.name().into(),
        speculative_support: "none".into(),
        context_size: config.ds4.distributed.context_size as u64,
        coordinator_layers: config
            .ds4
            .distributed
            .coordinator_layers
            .clone()
            .unwrap_or_default(),
        worker_layers: config
            .ds4
            .distributed
            .worker_layers
            .clone()
            .unwrap_or_default(),
        ds4_wire_schema: "ds4d-v1-hello40".into(),
        argv_profile_sha256: distributed_argv_profile,
    };
    distributed
        .validate()
        .context("distributed manifest validation failed")?;
    let distributed_json = serde_json::to_string_pretty(&distributed)?;
    util::write(
        &config.ds4.distributed.model_manifest,
        distributed_json.as_bytes(),
    )
    .context("write distributed manifest")?;
    util::tracing_log(&format!(
        "wrote distributed manifest -> {}",
        config.ds4.distributed.model_manifest.display()
    ));

    util::save_digest_cache(&cache_path, &digest_cache)?;

    Ok(())
}

/// Compute and persist the model digests used by install without generating
/// manifests or changing the installed service.
pub fn fingerprint_models(
    cache_path: &Path,
    standalone: &Path,
    distributed: &Path,
    dspark_support: Option<&Path>,
) -> Result<()> {
    let mut digest_cache = util::load_digest_cache(cache_path);
    for (path, label, key) in [
        (standalone, "standalone model", "standalone-model"),
        (distributed, "distributed model", "mxfp4-model"),
    ] {
        let (digest, _) = util::sha256_cached(path, label, key, &mut digest_cache)?;
        util::tracing_log(&format!(
            "{label}: sha256={digest}, size={} bytes",
            util::file_size(path)?
        ));
    }
    if let Some(path) = dspark_support {
        let (digest, _) = util::sha256_cached(
            path,
            "dspark support model",
            "dspark-support",
            &mut digest_cache,
        )?;
        util::tracing_log(&format!(
            "dspark support model: sha256={digest}, size={} bytes",
            util::file_size(path)?
        ));
    }
    util::save_digest_cache(cache_path, &digest_cache)?;
    util::tracing_log(&format!(
        "model SHA-256 cache saved -> {}",
        cache_path.display()
    ));
    Ok(())
}

/// Check that install can reuse the model digests without reading GGUF
/// contents. This is intentionally a separate preflight so a failed install
/// does not build or replace binaries when the cache is missing or stale.
pub fn verify_model_cache(
    cache_path: &Path,
    standalone: &Path,
    distributed: &Path,
    dspark_support: Option<&Path>,
    accept_metadata_change: bool,
) -> Result<()> {
    let mut digest_cache = util::load_digest_cache(cache_path);
    let original_cache = digest_cache.clone();
    for (path, label, key) in [
        (standalone, "standalone model", "standalone-model"),
        (distributed, "distributed model", "mxfp4-model"),
    ] {
        let _ =
            util::sha256_from_cache(path, label, key, &mut digest_cache, accept_metadata_change)?;
    }
    if let Some(path) = dspark_support {
        let _ = util::sha256_from_cache(
            path,
            "dspark support model",
            "dspark-support",
            &mut digest_cache,
            accept_metadata_change,
        )?;
    }
    if digest_cache != original_cache {
        util::save_digest_cache(cache_path, &digest_cache)?;
        util::tracing_log(&format!(
            "model SHA-256 cache metadata refreshed -> {}",
            cache_path.display()
        ));
    }
    Ok(())
}

fn model_digest(
    path: &Path,
    label: &str,
    key: &str,
    cache: &mut util::DigestCache,
) -> Result<String> {
    util::sha256_from_cache(path, label, key, cache, false)
}

/// The approved ds4 binary digest set. If `approved` is provided, it must include
/// the locally installed digest (fail closed otherwise). If empty, the locally
/// installed digest is the sole approved entry.
fn resolve_compatible_digests(local: &str, approved: &[String]) -> Result<Vec<String>> {
    let mut set: Vec<String> = if approved.is_empty() {
        vec![local.to_string()]
    } else {
        approved.to_vec()
    };
    set.sort();
    set.dedup();
    if !set.iter().any(|digest| digest == local) {
        anyhow::bail!(
            "local ds4 binary digest {local} is not in the approved compatible set; \
             pass --ds4-binary-digest with the approved digest(s)"
        );
    }
    Ok(set)
}

/// The verified DS4 source commit for the distributed manifest. It must come from
/// the operator (--ds4-source-commit); it cannot be derived from local files.
fn resolve_source_commit(explicit: Option<&str>) -> Result<String> {
    explicit
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .context("distributed manifest requires --ds4-source-commit (verified DS4 checkout commit)")
}

/// Read an existing distributed manifest if present and return its operator-only
/// fields so a re-install can preserve them. Returns None if absent/unreadable.
pub fn read_existing_distributed(path: &Path) -> Result<Option<DistributedManifest>> {
    if !path.is_file() {
        return Ok(None);
    }
    let bytes = std::fs::read(path)?;
    match serde_json::from_slice::<DistributedManifest>(&bytes) {
        Ok(manifest) => Ok(Some(manifest)),
        Err(error) => {
            util::tracing_log(&format!(
                "existing distributed manifest {} is not parseable: {error}",
                path.display()
            ));
            Ok(None)
        }
    }
}
