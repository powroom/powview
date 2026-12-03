//! `powview status`.

use serde_json::{Map, Value};

use crate::cli::args::Parsed;
use crate::cli::context::{AuthMode, Context};
use crate::cli::error::Error;
use crate::cli::http;
use crate::cli::output::{Output, yes_no};

/// `powview status [--json]`.
pub(crate) async fn status(
    context: &Context,
    output: &Output,
    parsed: &Parsed,
) -> Result<u8, Error> {
    parsed.positionals(&[])?;
    let state = http::api(context, "GET", "/api/auth/state", AuthMode::None, None).await?;
    let headers = context.auth_headers(AuthMode::Default).await?;
    let probe = http::raw_request(context, "GET", "/api/v1/connections", &headers, None).await?;
    let cli_ok = (200..=299).contains(&probe.status);
    let url = context.server_url.clone();

    if parsed.boolean("json") {
        let mut body = Map::new();
        body.insert("url".to_owned(), Value::String(url));
        body.insert("state".to_owned(), state);
        body.insert("cliAccess".to_owned(), Value::Bool(cli_ok));
        output.json(&Value::Object(body));
        return Ok(0);
    }

    let enabled = state
        .get("authEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let setup_required = state
        .get("setupRequired")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    output.line(&format!("Server: {url}"));
    output.line(&format!("Auth enabled: {}", yes_no(enabled)));
    output.line(&format!("Admin set up: {}", yes_no(!setup_required)));
    if cli_ok {
        output.line("CLI access: ok");
    } else if probe.status == 401 {
        output.line("CLI access: no (see the sign-in hint)");
        for line in crate::cli::context::SIGN_IN_HINT {
            output.line(line);
        }
    } else {
        output.line(&format!("CLI access: no (HTTP {})", probe.status));
    }
    Ok(0)
}
