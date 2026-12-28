//! `powview token ...` and `powview audit`.

use chrono::Utc;
use powview_core::auth::audit::AuditEntry;
use powview_core::auth::file::{ApiTokenInfo, TokenConnections, TokenScope as CoreTokenScope};
use reqwest::Method;

use crate::cli::args::{
    AuditArgs, Expiry, TokenCreateArgs, TokenListArgs, TokenRevokeArgs, TokenScope,
};
use crate::cli::context::{AuthMode, Context};
use crate::cli::error::Error;
use crate::cli::http::{self, Endpoint};
use crate::cli::output::{
    Output, expiry_status, fields, pretty_raw, render_table, short_time, wire_name, yes_no,
};
use crate::routes::auth::OkResponse;
use crate::routes::tokens::{ConnectionRefs, CreateTokenBody, CreatedTokenBody};

/// `powview token create <name> ...`.
pub(crate) async fn create(
    context: &Context,
    output: &Output,
    args: &TokenCreateArgs,
) -> Result<u8, Error> {
    let connections = (!args.conn.is_empty()).then(|| ConnectionRefs::Refs(args.conn.clone()));
    let body = CreateTokenBody {
        name: args.name.clone(),
        scope: args.scope.map(core_scope),
        connections,
        expires_in_days: args.expires.map(|expires| match expires {
            Expiry::Never => None,
            Expiry::Days(days) => Some(u32::from(days)),
        }),
    };
    let answer = http::api_send::<CreatedTokenBody, _>(
        context,
        Method::POST,
        &Endpoint::path(&["api", "v1", "tokens"]),
        AuthMode::Default,
        &body,
    )
    .await?;
    if args.json {
        output.line(&pretty_raw(&answer.raw)?)?;
        return Ok(0);
    }
    let created = answer.value;
    output.line(&created.token)?;
    output.line("")?;
    output.line("Save this token now. It is shown only once.")?;
    print_token_info(output, &created.info)?;
    Ok(0)
}

/// The scope the CLI flag names, as the core type the server uses.
fn core_scope(scope: TokenScope) -> CoreTokenScope {
    match scope {
        TokenScope::Read => CoreTokenScope::Read,
        TokenScope::Write => CoreTokenScope::Write,
        TokenScope::Admin => CoreTokenScope::Admin,
    }
}

/// The text form of a token's connection list: `all`, or the ids joined by commas.
fn connections_text(connections: &TokenConnections) -> String {
    match connections {
        TokenConnections::All => "all".to_owned(),
        TokenConnections::Ids(ids) => ids.join(","),
    }
}

fn print_token_info(output: &Output, info: &ApiTokenInfo) -> Result<(), Error> {
    let expires = match info.expires_at {
        Some(time) => format!(
            "{} ({})",
            short_time(time),
            expiry_status(Some(time), Utc::now())
        ),
        None => "never".to_owned(),
    };
    output.text(&fields(&[
        ("ID".to_owned(), info.id.clone()),
        ("Name".to_owned(), info.name.clone()),
        ("Scope".to_owned(), info.scope.as_str().to_owned()),
        (
            "Connections".to_owned(),
            connections_text(&info.connections),
        ),
        ("Expires".to_owned(), expires),
    ]))?;
    Ok(())
}

/// `powview token list [--json]`.
pub(crate) async fn list(
    context: &Context,
    output: &Output,
    args: &TokenListArgs,
) -> Result<u8, Error> {
    let answer = http::api::<Vec<ApiTokenInfo>>(
        context,
        Method::GET,
        &Endpoint::path(&["api", "v1", "tokens"]),
        AuthMode::Default,
    )
    .await?;
    if args.json {
        output.line(&pretty_raw(&answer.raw)?)?;
        return Ok(0);
    }
    let tokens = answer.value;
    if tokens.is_empty() {
        output.line("No API tokens yet. Create one with: powview token create <name>")?;
        return Ok(0);
    }
    let headers = [
        "ID",
        "NAME",
        "PREFIX",
        "SCOPE",
        "CONNECTIONS",
        "CREATED",
        "LAST USED",
        "EXPIRES",
    ]
    .map(ToOwned::to_owned)
    .to_vec();
    let rows = tokens
        .iter()
        .map(|token| {
            vec![
                token.id.clone(),
                token.name.clone(),
                token.prefix.clone(),
                token.scope.as_str().to_owned(),
                connections_text(&token.connections),
                short_time(token.created_at),
                match token.last_used_at {
                    Some(time) => short_time(time),
                    None => "never".to_owned(),
                },
                expiry_status(token.expires_at, Utc::now()),
            ]
        })
        .collect::<Vec<_>>();
    output.line(&render_table(&headers, &rows))?;
    Ok(0)
}

/// `powview token revoke <id>`.
pub(crate) async fn revoke(
    context: &Context,
    output: &Output,
    args: &TokenRevokeArgs,
) -> Result<u8, Error> {
    let id = args.id.as_str();
    http::api::<OkResponse>(
        context,
        Method::DELETE,
        &Endpoint::path(&["api", "v1", "tokens"]).segment(id),
        AuthMode::Default,
    )
    .await?;
    output.line(&format!("Revoked token {id}."))?;
    Ok(0)
}

/// `powview audit [--limit N] [--json]`.
pub(crate) async fn audit(
    context: &Context,
    output: &Output,
    args: &AuditArgs,
) -> Result<u8, Error> {
    let endpoint = Endpoint::path(&["api", "v1", "audit"]).query("limit", args.limit.to_string());
    let answer =
        http::api::<Vec<AuditEntry>>(context, Method::GET, &endpoint, AuthMode::Default).await?;
    if args.json {
        output.line(&pretty_raw(&answer.raw)?)?;
        return Ok(0);
    }
    let entries = answer.value;
    if entries.is_empty() {
        output.line("No audit entries yet.")?;
        return Ok(0);
    }
    let headers = [
        "TIME",
        "SOURCE",
        "ACTOR",
        "CONNECTION",
        "ACCESS",
        "OK",
        "MS",
        "SQL",
    ]
    .map(ToOwned::to_owned)
    .to_vec();
    let rows = entries
        .iter()
        .map(|entry| {
            Ok(vec![
                short_time(entry.at),
                wire_name(&entry.source)?,
                entry.actor.clone(),
                entry.connection_name.clone(),
                wire_name(&entry.access)?,
                yes_no(entry.ok).to_owned(),
                entry.duration_ms.to_string(),
                entry.sql.split_whitespace().collect::<Vec<_>>().join(" "),
            ])
        })
        .collect::<Result<Vec<_>, Error>>()?;
    output.line(&render_table(&headers, &rows))?;
    Ok(0)
}
