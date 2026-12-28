//! `powview status`.

use reqwest::{Method, StatusCode};
use serde::Serialize;
use serde_json::value::RawValue;

use crate::cli::args::StatusArgs;
use crate::cli::context::{AuthMode, Context};
use crate::cli::error::Error;
use crate::cli::http::{self, Endpoint};
use crate::cli::output::{Output, pretty_json, yes_no};
use crate::http::auth_store::AuthState;

/// The `--json` output of `powview status`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusJson<'a> {
    /// The server address the command used.
    url: &'a str,
    /// The answer of `GET /api/auth/state`, as the server sent it.
    state: &'a RawValue,
    /// Whether the command's credential may call the connection API.
    cli_access: bool,
}

/// `powview status [--json]`.
pub(crate) async fn status(
    context: &Context,
    output: &Output,
    args: &StatusArgs,
) -> Result<u8, Error> {
    let state = http::api::<AuthState>(
        context,
        Method::GET,
        &Endpoint::path(&["api", "auth", "state"]),
        AuthMode::None,
    )
    .await?;
    let headers = context.auth_headers(AuthMode::Default)?;
    let probe = http::exchange(
        context,
        Method::GET,
        &Endpoint::path(&["api", "v1", "connections"]),
        headers,
        None,
    )
    .await?;
    let probe_status = probe.status.as_u16();
    let cli_ok = probe.status.is_success();
    let url = context.server_url.as_str();

    if args.json {
        let report = StatusJson {
            url,
            state: &state.raw,
            cli_access: cli_ok,
        };
        output.line(&pretty_json(&serde_json::to_value(&report)?))?;
        return Ok(0);
    }

    let state = state.value;
    output.line(&format!("Server: {url}"))?;
    output.line(&format!("Auth enabled: {}", yes_no(state.auth_enabled)))?;
    output.line(&format!("Admin set up: {}", yes_no(!state.setup_required)))?;
    if cli_ok {
        output.line("CLI access: ok")?;
    } else if probe.status == StatusCode::UNAUTHORIZED {
        output.line("CLI access: no (see the sign-in hint)")?;
        for line in context.unauthorized_message(AuthMode::Default).lines() {
            output.line(line)?;
        }
    } else {
        output.line(&format!("CLI access: no (HTTP {probe_status})"))?;
    }
    Ok(0)
}
