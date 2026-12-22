use super::{ClientSession, HostService, ipc, is_plugin_peer, plugin_operator, response_id};
use crate::host_service::browser_live::{BrowserDelivery, BrowserStream};
use ddg_agents_proto::{
    host::{
        browser_live::{BROWSER_LIVE, BROWSER_LIVE_AGENT},
        browser_tabs::{BROWSER_TABS_LIST, BROWSER_TABS_SAVE},
    },
    rpc::{JSONRPC_VERSION, Request, RpcError},
};
use serde_json::{Value, json};
use std::{sync::atomic::Ordering, time::Duration};

pub(super) fn is_method(method: &str) -> bool {
    matches!(
        method,
        BROWSER_TABS_LIST | BROWSER_TABS_SAVE | BROWSER_LIVE | BROWSER_LIVE_AGENT
    )
}

fn denied() -> RpcError {
    RpcError::permission_denied("browser tabs require a framed operator connection")
}

pub(super) struct Delivery<'a> {
    pub(super) admission: u64,
    pub(super) reply: &'a mut Option<BrowserDelivery>,
    pub(super) stream: &'a mut Option<BrowserStream>,
}

pub(super) async fn dispatch(
    host: &HostService,
    session: &std::sync::Arc<ClientSession>,
    request: Request,
    framed: bool,
    delivery: Option<Delivery<'_>>,
) -> Result<Value, RpcError> {
    if request.method == BROWSER_LIVE_AGENT {
        if !framed
            || !session.live()
            || session.quic.is_some()
            || session.relay_seen.load(Ordering::Acquire)
            || !session.peer.as_ref().is_some_and(ipc::peer_is_current_user)
            || super::proxy_peer(session.peer)
            || is_plugin_peer(host, session)
        {
            return Err(RpcError::permission_denied(
                "browser live agent requires a direct local session connection",
            ));
        }
        if request.jsonrpc != JSONRPC_VERSION || !request.id.is_number() {
            return Err(RpcError::invalid_params(
                "invalid browser live request envelope",
            ));
        }
        let params = serde_json::from_value(request.params)
            .map_err(|_| RpcError::invalid_params("invalid browser live agent parameters"))?;
        let admission = delivery
            .as_ref()
            .map_or_else(|| host.browser_live_admission(), |delivery| delivery.admission);
        let (reply, guard) = host
            .browser_live_agent(params, admission, || {
                session.live() && !session.relay_seen.load(Ordering::Acquire)
            })
            .await?;
        if let Some(delivery) = delivery {
            *delivery.reply = Some(guard);
        }
        return Ok(json!(reply));
    }
    let authorize = || {
        if !session.live()
            || !plugin_operator(session)
            || session.relay_seen.load(Ordering::Acquire)
        {
            return Err(denied());
        }
        Ok(())
    };
    if !framed || request.params.get("session_token").is_some() || is_plugin_peer(host, session) {
        return Err(denied());
    }
    authorize()?;
    if session.quic.is_some() {
        if session.peer.is_some() {
            return Err(denied());
        }
    } else {
        let pid = session
            .peer
            .as_ref()
            .filter(|peer| ipc::peer_is_current_user(peer))
            .and_then(|peer| peer.pid)
            .ok_or_else(denied)?;
        if !tokio::time::timeout(Duration::from_secs(2), host.view_operator_pid(pid))
            .await
            .is_ok_and(|allowed| allowed)
        {
            return Err(denied());
        }
    }
    authorize()?;
    if is_plugin_peer(host, session) {
        return Err(denied());
    }
    if request.jsonrpc != JSONRPC_VERSION || request.id != response_id(&request.id) {
        return Err(RpcError::invalid_params(
            "invalid browser tabs request envelope",
        ));
    }
    let invalid = |_| RpcError::invalid_params("invalid browser tab parameters");
    if request.method == BROWSER_LIVE {
        if session.browser_handoff_veto.load(Ordering::Acquire)
            && request.params.get("op").and_then(Value::as_str) == Some("arm")
        {
            return Err(RpcError::permission_denied(
                "reconnect before arming after an unresolved browser control request",
            ));
        }
        if delivery.is_none()
            && request.params.get("op").and_then(Value::as_str) == Some("view")
            && request.params.pointer("/view/op").and_then(Value::as_str) == Some("stream")
        {
            return Err(denied());
        }
        let owner = session.clone();
        let (reply, guard, stream) = host
            .browser_live_op(
                serde_json::from_value(request.params).map_err(invalid)?,
                session.conn_id,
                session.quic.is_some(),
                authorize,
                std::sync::Arc::new(move || {
                    owner.live()
                        && plugin_operator(&owner)
                        && !owner.relay_seen.load(Ordering::Acquire)
                }),
            )
            .await?;
        if let Some(delivery) = delivery {
            *delivery.reply = guard;
            *delivery.stream = stream;
        }
        return Ok(json!(reply));
    }
    let tabs = if request.method == BROWSER_TABS_LIST {
        host.browser_tabs_list(
            serde_json::from_value(request.params).map_err(invalid)?,
            authorize,
        )?
    } else {
        host.browser_tabs_save_live(
            serde_json::from_value(request.params).map_err(invalid)?,
            session.conn_id,
            authorize,
        )
        .await?
    };
    authorize()?;
    Ok(json!(tabs))
}

#[cfg(all(test, unix))]
mod tests;
