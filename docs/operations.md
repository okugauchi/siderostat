# Operating siDeroStat

This guide covers normal day-to-day use of siDeroStat. For the Japanese guide, see
[docs/operations.ja.md](operations.ja.md).

## What the menu bar monitor shows

The menu bar monitor shows the current operating state, readiness, connection state, and current
inference progress. Throughput values describe the operation currently in progress and are not kept as
the current value after that operation ends.

When progress has not arrived for an extended period, the monitor may show a stale or stalled warning.
Treat that warning as a reason to pause new work and check the recovery guidance below.

The operating state describes how the Macs are working together:

| State | Meaning |
|---|---|
| `Solo Standalone` | This Mac is serving by itself. |
| `Paired Standalone` | The Macs are connected and authenticated, but distributed operation is not ready. |
| `Distributed (layer-parallel)` | Both Macs are cooperating on an inference. |
| `Distributed (tensor-parallel)` | Both TP children completed the RDMA handshake and generation warm-up. |

Model details are separate from the operating state. `MXFP4` describes model quantization; `DSpark`
describes speculative-execution support. Neither is a topology or operating-state name.

The two circles in the menu bar icon follow the reported operating mode: Solo Standalone is
green above/red below, Paired Standalone is green above/yellow below, and Distributed is green
above/green below for both LP and TP, with a connecting line. When the runtime is offline, both
circles are red even if the monitor retains a previous mode.

## Normal actions

The menu uses the following actions:

- `Restart siderostat-runtime`: restarts the managed inference service while preserving the current
  configuration. A short standalone or offline period can appear during the restart.
- `Start siderostat-runtime and enable automatic start`: starts the service and enables its background
  start behavior.
- `Stop siderostat-runtime and disable automatic start`: stops the service and disables its background
  start behavior. This does not remove siDeroStat from the Login Items list.
- `Open Login Items`: opens System Settings > General > Login Items. It is safe to open this at any time.
- `Quit siDeroStat`: quits only the menu bar application. It does not mean that user data has been deleted.

Use only one siDeroStat menu bar application. Do not launch a second copy or create a separate service
for the inference process.

## Using the local API

Applications on the same Mac can use this OpenAI-compatible endpoint:

```text
http://127.0.0.1:18080/v1
```

The endpoint remains local to the Mac by default. During a state change or service startup, a request
may receive HTTP 503 or HTTP 504. siDeroStat does not replay a failed request; the client application
must decide whether a retry is safe.

## Cable connection and distributed operation

When the Thunderbolt connection is attached, siDeroStat checks the connection, authentication, model
compatibility, and service readiness in order. It does not treat a cable signal alone as proof that
distributed operation is safe.

When the cable is removed or the other Mac becomes unavailable, siDeroStat returns to standalone
operation. Reconnect the cable and wait for the menu bar state to settle before starting a long-running
job.

## Connection mode

The connection mode is independent of the operating state and is chosen from the menu bar:

- `Automatic` — siDeroStat follows the connection state. This is the default. It moves to distributed
  operation when the peer becomes ready and returns to standalone when the peer is unavailable.
- `ForcedStandalone` — siDeroStat keeps this Mac local even while the peer stays visible. No TP,
  pairing, or promotion is started while this mode is selected, and the choice is preserved across
  restarts.

The selected mode is applied to the cluster through the operation-policy API, not as a display-only
setting. While a policy change is in progress, the menu shows the pending job and any busy reason.
Choosing `ForcedStandalone` before a long-running job keeps the Mac isolated from peer state changes.

## Qwen4 standalone

Version 0.4.2 accepts `ds4.standalone.quantization = "q4"`. The standalone profile is shared by
Solo Standalone and Paired Standalone. Q4 is not enabled for distributed inference. Existing
profiles and the example configuration keep their previous defaults.

For Qwen4-35B-A3B-Q4_K-Routed-BF16, select a DS4 build with native Qwen4 support through
`ds4.standalone.binary` and `ds4.standalone.working_directory`. These optional fields inherit
`ds4.binary` / `ds4.working_directory` when omitted. Set the standalone model to the real GGUF path,
choose a distinct profile ID/checkpoint and KV directory, and use `residency = "resident"`.
Remove SSD expert-cache options. BF16 n-grams remain disk-backed by DS4's default behavior;
resident here refers to the routed model weights. Set `ds4.dspark.enabled = false`; this setup does
not enable MTP or DSpark.

For an existing DeepSeek TP deployment, preserve all `ds4.distributed` fields, including the
verified `role_artifact` and `capability_manifest`, and keep `ds4.binary` / `ds4.working_directory`
pointing at the existing DeepSeek checkout. TP uses its approved role executable and the original
working directory (including its Metal kernels); standalone overrides never change the distributed
executable or working directory.

Prepare a separate candidate config, initially keeping its old existing manifest paths. Generate
only the new standalone manifest with full SHA-256 verification:

```sh
cargo xtask standalone-manifest --config /path/to/candidate.toml --output /path/to/new-standalone.json
```

The command validates the candidate config, hashes the standalone executable/model (and DSpark
support if configured), and uses the runtime's argv builder. It refuses existing output paths,
publishes a complete new file, and does not modify the candidate, active config, distributed
manifest, service, or digest cache. Change the candidate's `ds4.standalone.model_manifest` to the
new output only after it succeeds. Back up the active config before activation. A failed preparation
leaves the running service unchanged. Verify standalone generation and TP recovery after activation;
to roll back, restore the previous config with its original manifest and restart the service.

## DS4 Manager

The DS4 source, model, and activation manager is deferred to v0.5.0 or later
and is not included in v0.4.2.

## Web Search Bridge

An optional SearXNG-backed Web Search Bridge is available for the Responses API. It is off by default,
external access is opt-in, and SearXNG is never installed or started automatically. Search is bounded
and does not run the inference service's normal request queue. The bridge state and SearXNG health are
shown in the monitor.

## Recovery and canary checks

siDeroStat checks service responsiveness when recovery is requested. It does not include your prompts,
responses, credentials, or API keys in notifications or diagnostic output.

Automatic degraded recovery is disabled by default. When it is enabled by an administrator, it remains
bounded by an attempt limit and a cooldown period before another attempt is allowed. A failed recovery keeps admission closed rather than
repeatedly restarting the Macs. If a notification says that manual recovery is required, stop new batch
work, wait for any active request to finish, and contact the administrator instead of repeatedly selecting
restart.

Before starting an important long-running job, wait until the menu bar monitor shows the final ready
state on both Macs. If a recovery notification is still present, do not start the job.

## Safety and privacy

- Do not add a second siDeroStat or inference-service login item.
- Do not delete files under siDeroStat's application-support data while the service is running.
- Use `cargo xtask uninstall` instead of manually deleting files or stopping unrelated processes.
- Inference content, credentials, and API keys are not intended to appear in siDeroStat notifications.

## Tensor-parallel operation

TP is selected explicitly through `ds4.distributed.topology = "tensor-parallel"` and
`transport = "rdma"`; LP remains the default. Both nodes must run this startup implementation.
The existing control/discovery addresses identify the authenticated control connection.
`rdma_member_interface`, `rdma_address`, `rdma_device`, and `rdma_gid` identify the separate
RDMA member connection; `rdma_gid` is the numeric GID index. A bridge address alone is insufficient.
siDeroStat checks the existing configuration and does not enable RDMA or change network settings.

`model_manifest` must identify a schema-3 TP deployment. `capability_manifest` must approve stable,
explicit tensor-parallel support for the same source revision, model family, transport, and role
artifacts. The worker runs the approved `ds4`; the coordinator runs `ds4-server`.
An optional `role_artifact` may replace the local executable path only when its approved identity
matches the shared deployment. Model hash/size, context, binary hash, and distributed help digest
are checked before startup cleanup. These metadata files must be prepared and verified externally;
this change does not configure or certify a particular model.

Do not specify LP layer ranges, DSpark/SSD arguments, TCP transport, or overrides of managed TP
arguments. The configured context, device, and GID index are passed to the actual TP child.
The standalone executable/configuration must remain independently usable for fallback.

Startup closes admission and drains existing requests, prepares the worker, starts the coordinator,
checks both owned children and RDMA handshakes, then checks HTTP and runs a bounded internal
one-token generation. Public inference is enabled only after all checks succeed.
A failed startup closes admission and rolls back to verified standalone service after stopping the
owned TP child. During operation, a lost child/control connection closes admission and follows
`auto_demote`: when enabled, it stops the TP child and verifies standalone before reopening admission;
otherwise it requires manual intervention.
A failed drain, child stop, or standalone start requires manual intervention and keeps admission closed.
`auto_promote` controls automatic TP starts; automatic degraded-throughput recovery remains a separate
opt-in feature.

TP allows the initial failed attempt plus two retries. Failure counts and session numbers survive
standalone fallback and automatic process restarts. Repeated successful connections followed by faults
also consume this budget. A manual runtime restart, an applied ForcedStandalone-to-Automatic change,
or a validated deployment/RDMA identity change resets the budget. The reconcile action verifies a safe
standalone fallback without resetting it. Stopping the runtime keeps admission closed.

Software acceptance uses two-node control HTTP and injected child lifecycles. A physical two-Mac
RDMA test of this normal siDeroStat startup, disconnect/reconnect, Force, and restart path is still
required before deployment. Model selection and hardware acceptance are separate work.
