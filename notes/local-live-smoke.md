# Connector Bring-Up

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
