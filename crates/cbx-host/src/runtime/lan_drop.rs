//! Host ownership of the single on-demand LAN sharing session.

use std::sync::{Arc, Mutex};

use cbx_domain::LanDropConfig;
use cbx_sync::{LanDropIngestError, LanDropServer, LanDropShutdown, LanReceivedItem};

const MAX_RETIRING_SESSIONS: usize = 4;

#[derive(Clone, Default)]
pub(super) struct LanDropRegistry {
    state: Arc<Mutex<LanDropState>>,
    loopback_only: bool,
}

#[derive(Default)]
struct LanDropState {
    closing: bool,
    active: Option<LanDropShutdown>,
    retiring: Vec<LanDropShutdown>,
}

impl LanDropRegistry {
    pub(super) fn new(loopback_only: bool) -> Self {
        Self {
            loopback_only,
            ..Self::default()
        }
    }

    pub(super) fn start(
        &self,
        mut config: LanDropConfig,
        on_received: impl Fn(LanReceivedItem) -> Result<(), LanDropIngestError> + Send + Sync + 'static,
    ) -> Result<LanDropServer, String> {
        let mut state = self.state.lock().map_err(|_| "LAN sharing unavailable")?;
        if state.closing {
            return Err("LAN sharing is shutting down".to_owned());
        }
        state.retiring.retain(|session| !session.is_finished());
        if state
            .active
            .as_ref()
            .is_some_and(|session| !session.is_closed())
        {
            return Err("A LAN sharing session is already open".to_owned());
        }
        if let Some(active) = state.active.as_ref()
            && !active.is_finished()
            && state.retiring.len() >= MAX_RETIRING_SESSIONS
        {
            return Err("Previous LAN sharing sessions are still finishing".to_owned());
        }
        if let Some(active) = state.active.take()
            && !active.is_finished()
        {
            state.retiring.push(active);
        }
        if self.loopback_only {
            config.bind_ip = std::net::Ipv4Addr::LOCALHOST.to_string();
            config.advertise_host = Some(config.bind_ip.clone());
        }
        let server = LanDropServer::start(config, on_received).map_err(|err| err.to_string())?;
        state.active = Some(server.shutdown_handle());
        Ok(server)
    }

    pub(super) fn close(&self) {
        for session in self.mark_closing() {
            session.close();
        }
    }

    pub(super) fn drain(&self) {
        for session in self.mark_closing() {
            session.drain();
        }
    }

    fn mark_closing(&self) -> Vec<LanDropShutdown> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.closing = true;
        state
            .active
            .iter()
            .chain(&state.retiring)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpStream;
    use std::time::Duration;

    use super::*;

    #[test]
    fn runtime_lan_shutdown_stops_old_and_current_session_and_prevents_restart()
    -> Result<(), Box<dyn std::error::Error>> {
        let registry = LanDropRegistry::new(true);
        let config = LanDropConfig::default();
        let mut previous = registry.start(config.clone(), |_| Ok(()))?;
        assert!(registry.start(config.clone(), |_| Ok(())).is_err());
        let previous_port = previous.local_addr();
        assert!(previous_port.ip().is_loopback());
        previous.stop();
        let current = registry.start(config.clone(), |_| Ok(()))?;
        let current_port = current.local_addr();
        registry.close();
        registry.drain();

        assert!(!current.is_running());
        assert!(TcpStream::connect_timeout(&current_port, Duration::from_millis(100)).is_err());
        assert!(TcpStream::connect_timeout(&previous_port, Duration::from_millis(100)).is_err());
        assert!(registry.start(config, |_| Ok(())).is_err());
        assert!(current.shutdown_handle().is_finished());
        assert!(previous.shutdown_handle().is_finished());
        Ok(())
    }
}
