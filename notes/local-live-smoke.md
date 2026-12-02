# Connector And Claude SDK Sidecar Bring-Up

No automated live smoke exists in this tree. The one real-model test left is the
ignored `controllers::tests::real_local_model_cognition_modes_commit_speech`
(`crates/ghostlight/src/controllers.rs`), and a person runs it by hand with
`cargo test -p ghostlight -- --ignored real_local_model_cognition_modes_commit_speech`.
It needs either a local model server (`GHOSTLIGHT_LOCAL_ENDPOINT`) or the
connector (`GHOSTLIGHT_ACCEPTANCE_CONNECTOR=<host:port>` plus the systemd
credential below), and the `GHOSTLIGHT_CONTROLLER_*_MODEL`,
`GHOSTLIGHT_ACCEPTANCE_RUNTIME_ID` and `GHOSTLIGHT_ACCEPTANCE_PERSONA_PROSE_LOG`
variables. The release gate passes if one of three attempts commits; every
failed attempt's prose is kept.

## The connector

Ghostlight's connector lane speaks model-connector v4 to claude-connector, which
Eureka owns and runs on Yggdrasil at `127.0.0.1:4110`. Ghostlight is one of its
callers, identified as `ghostlight`. Connector models are `claude-haiku-5-5`,
`claude-sonnet-5-5` and `claude-opus-5-5`; any other name is refused
`ModelNotAllowed`. A required tool choice on `claude-sonnet-5-5` is refused as
an invalid request, and Ghostlight sends only `Auto`.

The connection key is never copied, printed or put in an environment variable.
`ConnectorBinding::key_path` names a file, read once when the port opens. Under
systemd that file is the credential the unit mounts:

```bash
sudo systemd-run --wait --pipe \
  -p LoadCredential=connector-key:/etc/gamecult/claude-connector/connection-ghostlight.key \
  -E GHOSTLIGHT_ACCEPTANCE_CONNECTOR=127.0.0.1:4110 ... <test binary> --ignored
```

The ignored `live_connector_v4_completes_plain_tool_and_schema_requests` runs the
same way (it needs only `CREDENTIALS_DIRECTORY`) and checks a plain, a tool and
an output-schema request on haiku and a plain request on sonnet.

Ghostlight's port is one shot
and returns a typed fault (`InferenceFaultClass`) whose disposition says whether
the owning flow may try again.

## Claude SDK route

`crates/ghostlight/src/sdk_inference.rs`'s `SdkInferencePort` gives any lane whose configured
model is `claude`-prefixed (matching `GHOSTLIGHT_SDK_MODEL_PREFIX`, default
`claude`) a second transport: a Node sidecar on the Claude Agent SDK instead of
the connector, so a session can run on the Claude subscription with no
connector budget.

**Operator prerequisites, none of which Ghostlight performs:**

1. Install the Claude Code CLI.
2. Sign in with `/login`, or mint a token with `claude setup-token`.
3. Verify the login with one plain `claude -p` query.

The harness never reads, copies, forwards, or logs that credential; the
sidecar inherits it from the ambient environment the same way the CLI does.

**Build the sidecar**, once the CLI login is verified:

```bash
npm --prefix sidecar/claude-sdk install
npm run sdk:build
```

`npm run sdk:build` is the root `package.json` alias for
`npm --prefix sidecar/claude-sdk run build`, emitting
`sidecar/claude-sdk/dist/main.js`.

**Environment**, in addition to the connector variables above:

```bash
GHOSTLIGHT_SDK_SIDECAR='F:\Projects\Ghostlight\sidecar\claude-sdk\dist\main.js'
GHOSTLIGHT_SDK_MODEL_PREFIX=claude   # optional; this is already the default
```


`GHOSTLIGHT_SDK_SIDECAR`'s absence means no SDK binding at all: a
`claude`-prefixed lane model then routes to the connector, which serves the
`claude-*-5-5` models itself. With both bound, a model the connector serves
(`claude-<tier>-5-5`) under the sidecar's prefix is refused at open
(`SidecarClaimsConnectorModel`) rather than stolen by the sidecar; a model
such as `claude-opus-5` still reaches the sidecar.
