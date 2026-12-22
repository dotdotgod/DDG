use ddg_agents_cloud::{
    client::Client,
    enrollment::{Host, LocalEnrollment},
    origin::Origin,
    store::Store,
};
use ddg_agents_proto::rpc::RpcError;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex, OwnedMutexGuard};

pub struct MeshSupervisor {
    state: PathBuf,
    host_id: String,
    lifecycle: Arc<Mutex<()>>,
    handed_off: AtomicBool,
    service: std::sync::Weak<crate::host_service::HostService>,
    quic: Mutex<Option<crate::quic_listener::Listener>>,
}

pub struct Pause {
    held: Option<OwnedMutexGuard<()>>,
    supervisor: Arc<MeshSupervisor>,
    resume_on_drop: bool,
}
impl Pause {
    pub fn handed_off(&mut self) {
        self.resume_on_drop = false;
        self.supervisor.handed_off.store(true, Ordering::Release);
    }
}
impl Drop for Pause {
    fn drop(&mut self) {
        drop(self.held.take());
        if self.resume_on_drop {
            let supervisor = self.supervisor.clone();
            tokio::spawn(async move {
                let _ = supervisor.resume().await;
            });
        }
    }
}

fn quic_relay_url<'a>(origin: &str, configured: Option<&'a str>) -> Option<&'a str> {
    // Stored Cloud origins are canonical and include the effective port.
    configured.or(match origin {
        "https://agent-api.dotdotgod.com:443" | "https://agent.dotdotgod.com:443" => {
            Some("https://relay.dotdotgod.com/")
        }
        _ => None,
    })
}

fn unavailable(_: impl std::fmt::Display) -> RpcError {
    RpcError::host_offline("Cloud remote access operation failed")
}
fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, RpcError> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(unavailable),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(unavailable(err)),
    }
}
fn save(path: &Path, value: &impl Serialize) -> Result<(), RpcError> {
    ddg_agents_os::fs::write_atomic(path, &serde_json::to_vec(value).map_err(unavailable)?)
        .map_err(unavailable)
}

impl MeshSupervisor {
    pub fn start(state: PathBuf, host_id: String, service: std::sync::Weak<crate::host_service::HostService>) -> Arc<Self> {
        let this = Arc::new(Self {
            state,
            host_id,
            lifecycle: Arc::new(Mutex::new(())),
            handed_off: AtomicBool::new(false),
            service,
            quic: Mutex::new(None),
        });
        let weak = Arc::downgrade(&this);
        tokio::spawn(async move {
            while let Some(supervisor) = weak.upgrade() {
                let _ = supervisor.resume().await;
                drop(supervisor);
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
        });
        this
    }

    pub async fn pause(self: &Arc<Self>) -> Result<Pause, RpcError> {
        let held = self.lifecycle.clone().lock_owned().await;
        let pause = Pause {
            held: Some(held),
            supervisor: self.clone(),
            resume_on_drop: true,
        };
        self.stop_quic().await;
        Ok(pause)
    }

    pub(crate) async fn stop_quic(&self) {
        let mut listener = self.quic.lock().await;
        if let Some(current) = listener.as_mut() {
            current.stop().await;
        }
        listener.take();
    }

    fn quic_path(&self) -> PathBuf {
        self.state.join("mesh-quic.json")
    }

    fn quic_origin(&self) -> Result<Option<String>, RpcError> {
        Ok(read::<Option<String>>(&self.quic_path())?.flatten())
    }

    async fn start_quic(&self, origin: &str) -> Result<(), RpcError> {
        let mut listener = self.quic.lock().await;
        if listener.is_some() { return Ok(()); }
        let host = self.host(origin).await?;
        let Some(LocalEnrollment::Enrolled(reg)) = host.local_enrollment().await.map_err(unavailable)? else {
            return Err(unavailable("host is not enrolled"));
        };
        let configured_relay = match std::env::var("DDG_MESH_RELAY_URL") {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(err) => return Err(unavailable(err)),
        };
        let relay = quic_relay_url(origin, configured_relay.as_deref());
        *listener = Some(
            crate::quic_listener::Listener::start(
                self.service.clone(), host, reg.machine_id, reg.organization_id, relay,
            )
            .await
            .map_err(unavailable)?,
        );
        Ok(())
    }

    async fn host(&self, origin: &str) -> Result<Host, RpcError> {
        let origin = Origin::parse(origin).map_err(unavailable)?;
        let store = Store::platform(self.state.clone())
            .await
            .map_err(unavailable)?;
        Host::new(
            Client::new(origin).map_err(unavailable)?,
            store,
            &self.host_id,
        )
        .map_err(unavailable)
    }

    async fn resume(&self) -> Result<(), RpcError> {
        let _held = self.lifecycle.lock().await;
        if !self.handed_off.load(Ordering::Acquire)
            && let Some(origin) = self.quic_origin()?
        {
            self.start_quic(&origin).await?;
        }
        Ok(())
    }

    pub async fn request(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let _held = self
            .lifecycle
            .try_lock()
            .map_err(|_| crate::admin::draining())?;
        match method {
            "mesh.quic_enable" | "mesh.enrollment_default" => {
                // A saved null means explicitly disabled, not a fresh install.
                if method == "mesh.enrollment_default"
                    && let Some(saved) = read::<Option<String>>(&self.quic_path())?
                {
                    return Ok(json!({"enabled": saved.as_deref().is_some_and(|s| Some(s) == params["cloudOrigin"].as_str())}));
                }
                let origin = params["cloudOrigin"].as_str().ok_or_else(|| RpcError::invalid_params("cloudOrigin required"))?;
                let origin = Origin::parse(origin).map_err(unavailable)?;
                if self.quic_origin()?.is_some_and(|saved| saved != origin.as_str()) {
                    return Err(RpcError::invalid_params("disable Cloud remote access before changing origin"));
                }
                self.start_quic(origin.as_str()).await?;
                if let Err(err) = save(&self.quic_path(), &Some(origin.as_str())) {
                    self.stop_quic().await;
                    return Err(err);
                }
                Ok(json!({"enabled":true}))
            }
            "mesh.quic_disable" => {
                save(&self.quic_path(), &Option::<String>::None)?;
                self.stop_quic().await;
                Ok(json!({"enabled":false}))
            }
            "mesh.status" => Ok(json!({
                "quicEnabled": self.quic_origin()?.is_some(),
            })),
            _ => Err(RpcError::not_found("unknown Cloud access method")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quic_relay_defaults_only_for_exact_production_origins() {
        for raw in [
            "https://agent-api.dotdotgod.com",
            "https://agent.dotdotgod.com:443/",
        ] {
            let origin = Origin::parse(raw).unwrap();
            assert_eq!(
                quic_relay_url(origin.as_str(), None),
                Some("https://relay.dotdotgod.com/")
            );
            assert_eq!(quic_relay_url(origin.as_str(), Some("")), Some(""));
        }
        for raw in [
            "https://agent-api.dotdotgod.com:8443",
            "https://agent.dotdotgod.com.example.invalid",
            "http://localhost:8080",
        ] {
            let origin = Origin::parse(raw).unwrap();
            assert_eq!(quic_relay_url(origin.as_str(), None), None);
            assert_eq!(
                quic_relay_url(origin.as_str(), Some("https://relay.example.invalid/")),
                Some("https://relay.example.invalid/")
            );
        }
    }

    #[tokio::test]
    async fn quic_disable_persists_disabled_without_poisoning_status() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_owned();
        save(&dir.join("mesh-enabled.json"), &true).unwrap();
        save(&dir.join("mesh-node.json"), &json!({"origin":"https://legacy.invalid"})).unwrap();
        let supervisor = MeshSupervisor::start(dir, "fixture".into(), std::sync::Weak::new());
        supervisor.resume().await.unwrap();
        assert_eq!(supervisor.quic_origin().unwrap(), None);
        assert!(supervisor.quic.lock().await.is_none());
        let origin = "https://fixture.invalid:443";
        save(&supervisor.quic_path(), &origin).unwrap();
        assert!(supervisor.request("mesh.quic_enable", &json!({"cloudOrigin":"https://other.invalid"})).await.is_err());
        assert_eq!(supervisor.request("mesh.status", &Value::Null).await.unwrap()["quicEnabled"], true);
        assert_eq!(supervisor.request("mesh.quic_disable", &Value::Null).await.unwrap()["enabled"], false);
        assert_eq!(supervisor.request("mesh.status", &Value::Null).await.unwrap()["quicEnabled"], false);
        let params = json!({"cloudOrigin": origin});
        assert_eq!(supervisor.request("mesh.enrollment_default", &params).await.unwrap()["enabled"], false);
        // No conflicting origin fence after disabling, including with an existing null file.
        assert_eq!(supervisor.quic_origin().unwrap(), None);
        save(&supervisor.quic_path(), &"https://other.invalid").unwrap();
        assert_eq!(supervisor.request("mesh.status", &Value::Null).await.unwrap()["quicEnabled"], true);
    }

    #[tokio::test]
    async fn retired_routes_are_not_loaded_or_modified() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_owned();
        let path = dir.join("routes.json");
        std::fs::write(&path, b"legacy data").unwrap();
        let supervisor = MeshSupervisor::start(dir, "fixture".into(), std::sync::Weak::new());
        // Let the no-op startup resume finish before exercising the admin gate.
        supervisor.resume().await.unwrap();
        assert_eq!(supervisor.request("mesh.status", &Value::Null).await.unwrap(), json!({"quicEnabled":false}));
        for method in ["mesh.routes_list", "mesh.expose", "mesh.unexpose", "mesh.route_enabled"] {
            let error = supervisor.request(method, &json!({"slug":"web","port":5173,"protocol":"http"})).await.unwrap_err();
            assert_eq!(error.message, "unknown Cloud access method");
        }
        assert_eq!(std::fs::read(path).unwrap(), b"legacy data");
    }
}
