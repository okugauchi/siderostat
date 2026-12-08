# siDeroStat

日本語版: [README.ja.md](README.ja.md)

siDeroStat lets two Apple silicon Macs work together as a two-node inference setup. The Macs are
connected by Thunderbolt, and siDeroStat changes between local and distributed operation as the
connection becomes ready or unavailable. It builds on the DS4 inference service (DwarfStar) and keeps
the inference service, its model, and your credentials local.

> [!NOTE]
> Distributed inference uses verified DeepSeek V4 Flash profiles. Version 0.4.2 also accepts
> Qwen4-35B-A3B routed Q4 for standalone operation; see the [operating guide](docs/operations.md#qwen4-standalone).
> Other models are not supported unless a release explicitly says otherwise.

> [!NOTE]
> siDeroStat supports exactly two Macs connected through Thunderbolt networking. Three or more Macs
> are not supported.

## Version 0.4.2 (build 42)

- Use Qwen4-35B-A3B-Q4_K-Routed-BF16 for Solo and Paired Standalone, with a dedicated
  executable, working directory, and verified model manifest. Existing DeepSeek distributed profiles
  keep their approved executable and Metal kernels. MTP is not enabled by this configuration.
- Show green/green menu icon circles for Distributed LP or TP and green/yellow for Paired Standalone.
- Validated on two Macs: build/signature checks, Qwen4 standalone generation in both states,
  automatic return to DeepSeek TP, and generation through both public API endpoints.

See the [release notes](docs/releases/v0.4.2.md) for configuration, validation, and rollback details.

## Features

- Operate each Mac locally when the other Mac is unavailable.
- Detect the connection and authentication state of both Macs.
- Move to distributed operation after both Macs are ready.
- Return to local operation when the connection or other Mac is unavailable.
- Choose the connection mode from the menu bar: `Automatic` follows the
  connection state, and `ForcedStandalone` keeps this Mac local even while
  the peer is visible.
- Run Mac-to-Mac tensor parallelism (TP) over the Thunderbolt connection when
  both Macs and the model support it. TP is gated by the selected connection
  mode, peer protocol negotiation, and upstream capability; it is never
  started against an unsupported peer.
- Provide an optional Web Search Bridge backed by SearXNG. Search is off by
  default, external access is opt-in, and the bridge never runs the
  inference service's normal request queue.
- Start, stop, and restart the managed inference service from the menu bar.
- Show operating state, readiness, and inference progress through the menu bar monitor and notifications.
- Keep inference content and credentials out of notifications and diagnostic output.

## Supported operating states

| State | Meaning |
|---|---|
| `Solo Standalone` | This Mac is serving by itself. |
| `Paired Standalone` | The Macs are connected and authenticated, but distributed operation is not ready. |
| `Distributed (layer-parallel)` | Both Macs are cooperating on an inference. |
| `Distributed (tensor-parallel)` | Both TP children completed the RDMA handshake and generation warm-up. |

The connection mode (`Automatic` / `ForcedStandalone`) is independent of these operating states:
`ForcedStandalone` keeps the Mac in standalone operation even while the peer stays visible, and
`Automatic` returns to following the connection state.

`MXFP4` is model quantization information. `DSpark` is speculative-execution support information.
They are model details, not operating-state or topology names.

## Requirements

- Two Apple silicon Macs with a supported macOS version.
- A Thunderbolt cable and Thunderbolt networking enabled on both Macs.
- A compatible inference service and model obtained from an approved source.

## Installation

Install the same `Siderostat-0.4.2-no-timestamp.pkg` artifact on both Macs by opening it in the macOS
Installer application and completing the administrator prompt. The package installs the official
`Siderostat.app` bundle; do not run `cargo xtask install` on these Macs.

If a Mac still has the legacy source installation, run `cargo xtask uninstall` once from that source
checkout before opening the package. This preserves configuration, secrets, models, runtime state, and cache.

The package is Developer ID signed, without notarization or a secure timestamp.
It is a manual-install artifact with `distribution_ready=false`.

The package can be built from the reviewed source revision with the developer workflow documented in
the [installation guide](docs/installation.md#build-and-install). It is then copied unchanged to the other Mac.

Connect the Thunderbolt cable after both Macs reach a normal standalone state.

For the complete procedure, see the [installation guide](docs/installation.md).

## Using siDeroStat

Use this local OpenAI-compatible endpoint in your client application:

```text
http://127.0.0.1:18080/v1
```

The menu bar monitor shows the current state and progress. During startup or a state change, a request
may temporarily fail with HTTP 503 or HTTP 504. siDeroStat does not replay a failed request, so the
client application must decide whether a retry is safe.

For uncompressed streaming responses from `/v1/chat/completions` and `/v1/completions`, an
interruption can produce an SSE `error` event without `[DONE]`. Clients should treat an error or a
missing completion marker as failure. Individual SSE events are limited to 1 MiB. If the client
connection itself is lost, the error event cannot be guaranteed; compressed streams retain
transport-error behavior.

While the runtime is shutting down, the menu bar can show when it is waiting for requests or operations,
stopping child processes, or reporting a stop failure. Short phases may finish between polls. If the
runtime is unreachable, the monitor shows `offline`; this does not confirm that child processes stopped.
When the service stops, active proxy requests are interrupted before owned child cleanup. The bundled
service requests a 600-second shutdown timeout, but macOS reported 60 seconds on both tested Macs.
Stalled operations or custom timeouts can exceed the effective deadline.
Before upgrading from an older build, finish active requests because the installed build's own stop
deadline remains in effect. Even when idle, a slow child stop can exceed that older deadline.

### Connection mode

From the menu bar you can choose the connection mode:

- `Automatic` — siDeroStat follows the connection state: it moves to
  distributed operation when the peer becomes ready and returns to standalone
  when it is unavailable. This is the default.
- `ForcedStandalone` — siDeroStat keeps this Mac local even while the peer
  is visible. No TP, pairing, or promotion is started while this mode is
  selected, and the choice is preserved across restarts.

The selected mode is applied to the cluster through the operation-policy API; it is not a display-only
setting. While a policy change is in progress, the menu shows the pending job and any busy reason.

### DS4 Manager

The DS4 source, model, and activation manager is deferred to v0.5.0 or later
and is not included in v0.4.2.

### Web Search Bridge

An optional SearXNG-backed Web Search Bridge is available for the Responses API. It is off by default,
external access is opt-in, and SearXNG is never installed or started automatically. Search is bounded
and does not run the inference service's normal request queue. The bridge state and SearXNG health are
shown in the monitor.

### Dry-run mode (development only)

`serve --dry-run` runs the node-to-node clustering (discovery, control plane, pairing, promotion,
demotion, recovery) without starting, stopping, or restarting a real ds4-server process. Startup
cleanup, restart reconcile, and persistent-state reads/writes are skipped. It is intended for
developing and validating the clustering logic itself.

```text
siderostat serve --dry-run
```

Dry-run mode is a development-only flag: it is never enabled by default and must be passed
explicitly. It does **not** serve real inference requests, so it must not be used in production.

## Limitations

- Only two Macs are supported.
- The Macs and model configurations must satisfy the compatibility requirements of the source revision.
- A short interruption can occur while the operating state changes or the inference service starts.
- Automatic degraded recovery is disabled by default. When enabled, recovery is bounded and does not
  bypass the inference service's normal request queue.
- Mac-to-Mac tensor parallelism uses the normal startup and recovery path with verified role
  artifacts, RDMA capability, child handshakes, HTTP readiness, and a generation warm-up.
  Build 42 was also validated on two physical Macs with Qwen4 standalone generation and automatic
  recovery to DeepSeek V4.1 Flash 1017 Q2 TP. This validates the tested configuration; other model
  or hardware combinations require their own acceptance. See the [release notes](docs/releases/v0.4.2.md)
  and [TP operation](docs/operations.md#tensor-parallel-operation).
- RDMA transport and distributed DSpark optimization are not reimplemented; TP follows the upstream
  DS4 main contract.
- `serve --dry-run` is a development-only clustering check and does not process real inference.

## End-user documentation

- [Installation guide](docs/installation.md) · [日本語](docs/installation.ja.md)
- [Operations guide](docs/operations.md) · [日本語](docs/operations.ja.md)
- [V4.1 Flash 1017 Q2 setup and download guide (Japanese)](docs/tp-v41-1017-setup.ja.md)
- [Troubleshooting guide](docs/troubleshooting.md) · [日本語](docs/troubleshooting.ja.md)
