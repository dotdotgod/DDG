use super::*;
use crate::browser_view::annotation::{AnnotationAgent, Recipient, RecipientBinding};

pub(super) fn agent_for(tab: &TabView, activity: Option<&TabActivity>) -> Option<AnnotationAgent> {
    let key = tab.runtime_agent_for(activity)?;
    let foreground = activity?.foreground.as_ref()?;
    Some((foreground.pid, key))
}

impl Desktop {
    // Also used at creation, before the new view can be the selected ticket.
    fn pinned_browser_agent(&self, pin: &BrowserActionParent) -> Option<(&TabView, AnnotationAgent)> {
        if !matches!(pin.parent.transport, HostTransport::Local { .. }) { return None; }
        let (machine, tab) = running_parent(&self.machines, &pin.parent)?;
        let ConnectionState::Connected { host_id, conn_id, .. } = &machine.conn_state else { return None };
        if !machine.has_live_catalog() || tab.plugin_owned || host_id != &pin.connection.0 || *conn_id != pin.connection.1 {
            return None;
        }
        Some((tab, agent_for(tab, tab.activity.as_ref())?))
    }

    pub(super) fn default_browser_agent(&self, pin: &BrowserActionParent) -> Option<AnnotationAgent> {
        let (tab, agent) = self.pinned_browser_agent(pin)?;
        tab.agent_profile.as_ref().map(|_| agent)
    }

    pub(super) fn arm_new_local_browser(&self, view: &Entity<BrowserView>, cx: &mut Context<Self>) {
        if let Some(agent) = view.read(cx).tools_parent.as_ref().and_then(|pin| self.default_browser_agent(pin)) {
            view.update(cx, |view, cx| view.arm_local_agent(agent, cx));
        }
    }

    pub(crate) fn browser_tools_context(
        &self, ticket: u64, pin: &BrowserActionParent, pointer: bool,
    ) -> Option<(&TabView, AnnotationAgent)> {
        if self.selected_browser_ticket() != Some(ticket) || pointer && (self.service_browsers.terminal_focused
            || self.active_overlay.is_some() || self.recovery_review_has_input()) {
            return None;
        }
        let child = self.browser_child(ticket)?;
        if child.scope.is_some() { return None; }
        let (tab, agent) = self.pinned_browser_agent(pin)?;
        if let Some(room) = &child.standalone {
            if self.browser_session_room().as_ref() != Some(room)
                || !self.room()?.tabs.iter().any(|candidate| candidate.id == tab.id) {
                return None;
            }
        } else if child.parent != pin.parent {
            return None;
        }
        Some((tab, agent))
    }

    pub(crate) fn browser_tools_recipient(
        &self, ticket: u64, pin: &BrowserActionParent, pointer: bool,
    ) -> Result<Recipient, &'static str> {
        let (tab, agent) = self.browser_tools_context(ticket, pin, pointer).ok_or("Browser tools need the original running local agent in the foreground.")?;
        if pointer && tab.agent_profile.is_none() {
            return Err("Page control needs a DDG-launched local agent.");
        }
        let client = self.bridge.client(&pin.parent.host).ok_or("Agent connection unavailable.")?;
        let run = pin.parent.run.clone();
        let binding = client.bind_browser_parent(&pin.connection.0, pin.connection.1, run.0.clone(), run.1)
            .ok_or("Browser tools need the original connection to the agent.")?;
        Ok(Recipient { binding: RecipientBinding::Local(binding), runtime: self.bridge.cloud_runtime(), run, agent })
    }

    pub(crate) fn browser_annotation_recipient(&self, ticket: u64) -> Result<Recipient, &'static str> {
        let child = self.browser_child(ticket).ok_or("Browser’s parent changed.")?;
        if self.service_browsers.selected != Some(ticket) {
            return Err("Select this Browser before annotating.");
        }
        if child.standalone.is_some() || child.scope.is_some() || !matches!(child.parent.transport, HostTransport::Local { .. }) {
            return Err("Annotation is only available for local agent Browsers.");
        }
        let (machine, tab) = running_parent(&self.machines, &child.parent)
            .ok_or("Browser’s parent changed.")?;
        let agent = agent_for(tab, tab.activity.as_ref())
            .ok_or("Annotation needs a running local agent, not a terminal.")?;
        let ConnectionState::Connected { host_id, conn_id, .. } = &machine.conn_state else {
            return Err("Annotation needs the original connection to the agent.");
        };
        let connection = child.annotation_connection.as_ref()
            .filter(|conn| conn.identity().as_ref() == Some(&(host_id.clone(), *conn_id)))
            .ok_or("Annotation needs the original connection to the agent.")?;
        let run = child.parent.run.clone();
        let binding = connection.bind_browser_parent(run.0.clone(), run.1)
            .ok_or("Annotation needs the original connection to the agent.")?;
        Ok(Recipient { binding: RecipientBinding::Local(binding), runtime: self.bridge.cloud_runtime(), run, agent })
    }

    pub(crate) fn refresh_browser_annotation_agent(&self, host: &str, activity: &TabActivity, cx: &mut Context<Self>) {
        for child in self.service_browsers.active.values().flat_map(|handles| handles.values()) {
            if child.parent.host != host { continue; }
            if child.view.read(cx).is_host_backed() {
                let mut parent = child.parent.clone();
                parent.run = (activity.tab_id.clone(), activity.run_generation);
                let agent = running_parent(&self.machines, &parent).and_then(|(_, tab)| agent_for(tab, Some(activity)));
                child.view.update(cx, |view, cx| view.revalidate_remote_foreground(&activity.tab_id, activity.run_generation, agent, cx));
                continue;
            }
            let pin = child.view.read(cx).tools_parent.as_ref();
            let parent = match pin {
                Some(pin) => &pin.parent,
                None if child.annotation_connection.is_some() => &child.parent,
                None => continue,
            };
            if parent.host != host || parent.run.0 != activity.tab_id || parent.run.1 != activity.run_generation { continue; }
            let agent = running_parent(&self.machines, parent).and_then(|(_, tab)| agent_for(tab, Some(activity)));
            child.view.update(cx, |view, cx| {
                view.revalidate_annotation_agent(agent, cx);
                view.revalidate_local_agent_foreground(agent, cx);
            });
        }
    }
}
