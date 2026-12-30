#[path = "xim_preedit.rs"]
mod xim_preedit;

use std::default::Default;

use x11rb::protocol::{Event, xproto};
use xim::{AHashMap, AttributeName, Client, ClientError, ClientHandler, InputStyle};

pub enum XimCallbackEvent {
    XimXEvent(x11rb::protocol::Event),
    XimPreeditEvent(xproto::Window, String),
    XimCommitEvent(xproto::Window, String),
}

pub struct XimHandler {
    pub im_id: u16,
    pub ic_id: u16,
    connected: bool,
    ready: bool,
    pub window: xproto::Window,
    preedit: xim_preedit::Preedit,
    pending_creations: usize,
    early_keys: Vec<xproto::KeyPressEvent>,
    context_window: Option<xproto::Window>,
    pub last_callback_event: Option<XimCallbackEvent>,
}

impl XimHandler {
    pub fn bind_window(&mut self, window: xproto::Window) {
        if self.window != window {
            self.reset_preedit();
            self.context_window = None;
            self.early_keys.clear();
            self.window = window;
        }
    }

    fn accepts(&self, im: u16, ic: u16) -> bool {
        self.connected
            && self.im_id == im
            && self.ic_id == ic
            && self.context_window == Some(self.window)
            && self.window != 0
    }

    pub fn can_create_context(&self) -> bool {
        self.ready && self.window != 0 && self.context_window.is_none()
    }

    pub fn routes_keys(&self) -> bool {
        self.connected || self.pending_creations != 0
    }

    pub fn connected_to_server(&self) -> bool {
        self.connected
    }

    pub fn take_pending_keys(&mut self) -> Vec<xproto::KeyPressEvent> {
        std::mem::take(&mut self.early_keys)
    }

    pub fn active(&self) -> bool {
        self.accepts(self.im_id, self.ic_id)
    }

    pub fn requested_context(&mut self) {
        self.pending_creations += 1;
        self.context_window = None;
    }

    pub fn forward_key<C: Client<XEvent = xproto::KeyPressEvent>>(
        &mut self,
        client: &mut C,
        event: xproto::KeyPressEvent,
    ) -> Result<(), ClientError> {
        if event.event != self.window || self.window == 0 {
            return Ok(());
        }
        if self.pending_creations > 0 {
            if self.early_keys.len() >= 128 {
                return Err(ClientError::InvalidReply);
            }
            self.early_keys.push(event);
            return Ok(());
        }
        if !self.accepts(self.im_id, self.ic_id) {
            return Err(ClientError::InvalidReply);
        }
        client.forward_event(
            self.im_id,
            self.ic_id,
            xim::ForwardEventFlag::empty(),
            &event,
        )
    }

    pub fn reset_preedit(&mut self) {
        self.preedit.reset();
        self.last_callback_event = None;
    }

    fn update_preedit(&mut self, first: i32, removed: i32, text: &str) {
        if let Some(snapshot) = self.preedit.draw(first, removed, text) {
            self.last_callback_event =
                Some(XimCallbackEvent::XimPreeditEvent(self.window, snapshot));
        }
    }

    fn finish_preedit(&mut self) {
        if self.preedit.reset() {
            self.last_callback_event = Some(XimCallbackEvent::XimPreeditEvent(
                self.window,
                String::new(),
            ));
        }
    }

    pub fn new() -> Self {
        Self {
            im_id: Default::default(),
            ic_id: Default::default(),
            connected: false,
            ready: false,
            window: Default::default(),
            preedit: Default::default(),
            pending_creations: 0,
            early_keys: Vec::new(),
            context_window: None,
            last_callback_event: None,
        }
    }
}

impl<C: Client<XEvent = xproto::KeyPressEvent>> ClientHandler<C> for XimHandler {
    fn handle_connect(&mut self, client: &mut C) -> Result<(), ClientError> {
        client.open("C")
    }

    fn handle_open(&mut self, client: &mut C, input_method_id: u16) -> Result<(), ClientError> {
        self.im_id = input_method_id;

        client.get_im_values(input_method_id, &[AttributeName::QueryInputStyle])
    }

    fn handle_get_im_values(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        _attributes: AHashMap<AttributeName, Vec<u8>>,
    ) -> Result<(), ClientError> {
        if input_method_id != self.im_id {
            return Ok(());
        }
        self.ready = true;
        if self.window == 0 {
            return Ok(());
        }
        let ic_attributes = client
            .build_ic_attributes()
            .push(AttributeName::InputStyle, InputStyle::PREEDIT_CALLBACKS)
            .push(AttributeName::ClientWindow, self.window)
            .push(AttributeName::FocusWindow, self.window)
            .build();
        client.create_ic(input_method_id, ic_attributes)?;
        self.requested_context();
        Ok(())
    }

    fn handle_create_ic(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        if input_method_id != self.im_id {
            return Ok(());
        }
        if self.pending_creations == 0 {
            return Ok(());
        }
        self.pending_creations -= 1;
        if self.pending_creations != 0 || self.window == 0 {
            return client.destroy_ic(input_method_id, input_context_id);
        }
        if self.connected && self.ic_id != input_context_id {
            client.destroy_ic(self.im_id, self.ic_id)?;
        }
        self.reset_preedit();
        self.connected = true;
        self.ic_id = input_context_id;
        self.context_window = Some(self.window);
        client.set_focus(self.im_id, self.ic_id)?;
        for event in std::mem::take(&mut self.early_keys) {
            self.forward_key(client, event)?;
        }
        Ok(())
    }

    fn handle_commit(
        &mut self,
        _client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
        text: &str,
    ) -> Result<(), ClientError> {
        if !self.accepts(input_method_id, input_context_id) {
            return Ok(());
        }
        self.preedit.reset();
        self.last_callback_event = Some(XimCallbackEvent::XimCommitEvent(
            self.window,
            String::from(text),
        ));
        Ok(())
    }

    fn handle_forward_event(
        &mut self,
        _client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
        _flag: xim::ForwardEventFlag,
        xev: C::XEvent,
    ) -> Result<(), ClientError> {
        if !self.accepts(input_method_id, input_context_id) {
            return Ok(());
        }
        if xev.event != self.window {
            return Ok(());
        }
        match xev.response_type {
            x11rb::protocol::xproto::KEY_PRESS_EVENT => {
                self.last_callback_event = Some(XimCallbackEvent::XimXEvent(Event::KeyPress(xev)));
            }
            x11rb::protocol::xproto::KEY_RELEASE_EVENT => {
                self.last_callback_event =
                    Some(XimCallbackEvent::XimXEvent(Event::KeyRelease(xev)));
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_close(&mut self, client: &mut C, _input_method_id: u16) -> Result<(), ClientError> {
        self.finish_preedit();
        self.ready = false;
        self.connected = false;
        self.context_window = None;
        self.pending_creations = 0;
        self.early_keys.clear();
        client.disconnect()
    }

    fn handle_preedit_start(
        &mut self,
        _client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        if !self.accepts(input_method_id, input_context_id) {
            return Ok(());
        }
        self.finish_preedit();
        Ok(())
    }

    fn handle_preedit_done(
        &mut self,
        _client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        if !self.accepts(input_method_id, input_context_id) {
            return Ok(());
        }
        self.finish_preedit();
        Ok(())
    }

    fn handle_preedit_draw(
        &mut self,
        _client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
        _caret: i32,
        chg_first: i32,
        chg_len: i32,
        status: xim::PreeditDrawStatus,
        preedit_string: &str,
        feedbacks: Vec<xim::Feedback>,
    ) -> Result<(), ClientError> {
        if !self.accepts(input_method_id, input_context_id) {
            return Ok(());
        }
        // Feedback-only updates contain no replacement string.
        if status.contains(xim::PreeditDrawStatus::NO_STRING)
            && !status.contains(xim::PreeditDrawStatus::NO_FEEDBACK)
            && !feedbacks.is_empty()
        {
            return Ok(());
        }
        self.update_preedit(chg_first, chg_len, preedit_string);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_disarms_old_context_even_before_the_create_reply() {
        let mut h = XimHandler::new();
        h.connected = true;
        h.im_id = 7;
        h.ic_id = 9;
        h.bind_window(11);
        h.context_window = Some(11);
        assert!(h.accepts(7, 9));
        assert!(!h.accepts(8, 9));
        assert!(!h.accepts(7, 8));
        h.bind_window(22);
        assert!(!h.accepts(7, 9));
        h.bind_window(11);
        assert!(!h.accepts(7, 9));
    }

    #[test]
    fn switching_while_waiting_discards_only_old_window_keys() {
        let mut h = XimHandler::new();
        h.bind_window(11);
        assert!(!h.can_create_context());
        h.ready = true;
        assert!(h.can_create_context());
        h.requested_context();
        assert!(h.routes_keys());
        h.early_keys.push(xproto::KeyPressEvent {
            event: 11,
            detail: 42,
            ..Default::default()
        });
        h.bind_window(22);
        assert!(h.early_keys.is_empty());
        assert!(!h.active());
        assert!(h.can_create_context());
    }

    #[test]
    fn window_change_invalidates_pending_preedit_and_duplicate_done_is_inert() {
        let mut h = XimHandler::new();
        h.bind_window(11);
        h.update_preedit(0, 0, "你");
        h.bind_window(11);
        h.update_preedit(1, 0, "好");
        assert!(
            matches!(h.last_callback_event.take(), Some(XimCallbackEvent::XimPreeditEvent(11, s)) if s == "你好")
        );
        h.update_preedit(1, 1, "们");
        h.bind_window(22);
        assert!(h.last_callback_event.is_none());
        h.update_preedit(1, 0, "界");
        assert!(h.last_callback_event.is_none());
        h.update_preedit(0, 0, "新");
        assert!(
            matches!(h.last_callback_event.take(), Some(XimCallbackEvent::XimPreeditEvent(22, s)) if s == "新")
        );
        h.finish_preedit();
        assert!(
            matches!(h.last_callback_event.take(), Some(XimCallbackEvent::XimPreeditEvent(22, s)) if s.is_empty())
        );
        h.finish_preedit();
        assert!(h.last_callback_event.is_none());
    }
}
