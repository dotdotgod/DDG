//! Personal Cloud operator scope for terminal and Browser Services.

pub fn is_machine_id(id: &str) -> bool {
    id.len() == 36 && uuid::Uuid::parse_str(id).is_ok()
}
use crate::{
    HostProfile, HostTransport,
    mesh::{OperatorDial, Scope},
    quic_service::ServiceTarget,
};
use ddg_agents_cloud::{
    auth::{Operator, Organization},
    enrollment::Machine,
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Cloud(#[from] ddg_agents_cloud::Error),
    #[error("machine is not ready for Cloud mesh")]
    NotReady,
    #[error("Cloud connection context changed")]
    Stale,
    #[error("Cloud connection unavailable")]
    Unavailable,
    #[error("mesh selection storage unavailable")]
    Storage,
}

#[derive(Clone)]
pub struct Selection {
    pub scope: Scope,
    pub org_kind: String,
}

pub struct MeshOperator {
    operator: Operator,
}

impl MeshOperator {
    pub fn new(operator: Operator) -> Self {
        Self { operator }
    }

    pub async fn terminal_selection(&self, org: &Organization) -> Result<Selection, Error> {
        if org.kind != "personal" || org.role != "owner" {
            return Err(Error::NotReady);
        }
        let session = self.operator.session().await?;
        Ok(Selection {
            scope: Scope {
                cloud_origin: self.operator.client().origin().as_str().into(),
                account_id: session.account.user_id.to_string(),
                organization_id: org.id.to_string(),
                operator_session_id: session.session_id.to_string(),
            },
            org_kind: org.kind.clone(),
        })
    }

    pub fn terminal_dial(&self, selection: &Selection, machine: &Machine) -> Result<(HostProfile, OperatorDial), Error> {
        let scope = &selection.scope;
        if selection.org_kind != "personal"
            || scope.cloud_origin != self.operator.client().origin().as_str()
            || scope.organization_id != machine.organization_id.to_string()
            || machine.host_id.trim().is_empty()
        {
            return Err(Error::NotReady);
        }
        Ok((HostProfile {
            id: format!("cloud:{}", machine.machine_id),
            label: machine.display_name.clone(),
            expected_host_id: Some(machine.host_id.clone()),
            transport: HostTransport::CloudMesh {
                cloud_origin: scope.cloud_origin.clone(),
                organization_id: scope.organization_id.clone(),
                machine_id: machine.machine_id.to_string(),
            },
        }, OperatorDial {
            scope: scope.clone(),
            operator: self.operator.clone(),
            machine: machine.machine_id,
            session: scope.operator_session_id.parse().map_err(|_| Error::Storage)?,
            reconnect_hint: Default::default(),
            relay_slot: None,
        }))
    }

    /// Bind a fresh service consumer to one parent run and operator session.
    pub fn service_target(
        &self,
        selection: &Selection,
        machine: &Machine,
        parent_session_id: &str,
        run_generation: u64,
    ) -> Result<ServiceTarget, Error> {
        let (profile, dial) = self.terminal_dial(selection, machine)?;
        Ok(ServiceTarget::new(
            dial,
            profile.expected_host_id.ok_or(Error::NotReady)?,
            parent_session_id.into(),
            run_generation,
            uuid::Uuid::new_v4(),
        ))
    }
}
