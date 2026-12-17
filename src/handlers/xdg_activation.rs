use std::collections::VecDeque;
use std::time::Duration;

use crate::backend::Backend;
use crate::state::{ActivatedWith, InputSerial, State, root_surface};
use smithay::input::Seat;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::Serial;
use smithay::wayland::xdg_activation::{
    XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
};

/// How long a token stays usable.
const TOKEN_LIFETIME: Duration = Duration::from_secs(30);

impl<BackendData: Backend + 'static> State<BackendData> {
    /// Whether `a` and `b` belong to the same surface tree (or popup/toplevel
    /// family), so a client clicking a subsurface or popup can pass its
    /// toplevel in `set_surface`.
    fn same_window(&self, a: &WlSurface, b: &WlSurface) -> bool {
        root_surface(a) == root_surface(b)
            || self
                .toplevel_of(a)
                .is_some_and(|t| Some(t) == self.toplevel_of(b))
    }
}

/// Validate a token request's `serial` and optional `req_surface` against
/// `history` (input serials delivered to clients, newest at the back) and the
/// current keyboard/pointer focus + `enter` serials.
fn validate_token<C: PartialEq, S>(
    history: &VecDeque<InputSerial<C, S>>,
    client_id: &C,
    serial: Serial,
    req_surface: Option<&S>,
    kbd_focus: Option<(&C, &S, Option<Serial>)>,
    ptr_focus: Option<(&C, &S, Option<Serial>)>,
    same_window: impl Fn(&S, &S) -> bool,
) -> bool {
    let latest_surface = history
        .back()
        .filter(|entry| &entry.client_id == client_id)
        .map(|entry| &entry.surface);

    let matches_req = |surface: &S| req_surface.is_none_or(|req| same_window(req, surface));
    let is_active = |surface: &S| {
        kbd_focus.is_some_and(|(c, f, _)| c == client_id && same_window(f, surface))
            || ptr_focus.is_some_and(|(c, f, _)| c == client_id && same_window(f, surface))
            || latest_surface.is_some_and(|f| same_window(f, surface))
    };

    if history.iter().rev().any(|entry| {
        entry.serial == serial
            && &entry.client_id == client_id
            && matches_req(&entry.surface)
            && is_active(&entry.surface)
    }) {
        return true;
    }

    // The spec also allows a focus (`enter`) event serial while that surface
    // holds focus.
    let matches_enter = |focus: Option<(&C, &S, Option<Serial>)>| {
        focus.is_some_and(|(c, surface, enter)| {
            c == client_id && enter == Some(serial) && matches_req(surface)
        })
    };
    matches_enter(kbd_focus) || matches_enter(ptr_focus)
}

impl<BackendData: Backend + 'static> XdgActivationHandler for State<BackendData> {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.xdg_activation_state
    }

    /// A token must carry a serial delivered to the requesting client on this
    /// seat, for a window that still holds focus or received the most recent
    /// input. When `set_surface` is sent, it must belong to that same window.
    fn token_created(&mut self, _token: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        // Smithay never drops a token itself.
        self.xdg_activation_state
            .retain_tokens(|_, data| data.timestamp.elapsed() < TOKEN_LIFETIME);
        let Some((serial, seat)) = &data.serial else {
            return false;
        };
        if Seat::from_resource(seat).as_ref() != Some(&self.seat) {
            return false;
        }
        let Some(client_id) = data.client_id.as_ref() else {
            return false;
        };
        let keyboard = self.seat.get_keyboard().unwrap();
        let pointer = self.seat.get_pointer().unwrap();
        let kbd = keyboard
            .current_focus()
            .and_then(|s| Some((s.client()?.id(), s, keyboard.last_enter())));
        let ptr = pointer
            .current_focus()
            .and_then(|s| Some((s.client()?.id(), s, pointer.last_enter())));

        validate_token(
            &self.input_serials,
            client_id,
            *serial,
            data.surface.as_ref(),
            kbd.as_ref().map(|(c, s, e)| (c, s, *e)),
            ptr.as_ref().map(|(c, s, e)| (c, s, *e)),
            |a, b| self.same_window(a, b),
        )
    }

    /// A live token is consumed on use, focuses the toplevel if it's mapped
    /// and the session is unlocked, and is kept on it either way so the
    /// client that got the token can tell which toplevel used it
    /// (`mx_foreign_toplevel_info_v1.activation_token`).
    fn request_activation(
        &mut self,
        token: XdgActivationToken,
        token_data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        self.xdg_activation_state.remove_token(&token);
        if token_data.timestamp.elapsed() >= TOKEN_LIFETIME || self.is_locked() {
            return;
        }
        if let (Some(ws), Some(client)) = (self.toplevels.get_mut(&surface), token_data.client_id) {
            ws.activated_with = Some(ActivatedWith {
                token: token.as_str().to_owned(),
                client,
            });
        }
        let window = self
            .space
            .elements()
            .find(|w| w.toplevel().is_some_and(|tl| tl.wl_surface() == &surface))
            .cloned();
        if let Some(window) = window {
            self.show_window(&window);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn serial(n: u32) -> Serial {
        Serial::from(n)
    }

    fn push(history: &mut VecDeque<InputSerial<u32, u32>>, client_id: u32, surface: u32, s: u32) {
        history.push_back(InputSerial {
            client_id,
            surface,
            serial: serial(s),
        });
    }

    #[test]
    fn accepts_delivered_serial_on_active_surface() {
        let mut history = VecDeque::new();
        push(&mut history, 1, 10, 100);
        assert!(validate_token(
            &history,
            &1,
            serial(100),
            Some(&10),
            None,
            None,
            |a, b| a == b,
        ));
    }

    #[test]
    fn rejects_forged_future_or_unknown_serial() {
        let mut history = VecDeque::new();
        push(&mut history, 1, 10, 100);
        assert!(!validate_token(
            &history,
            &1,
            serial(101),
            Some(&10),
            Some((&1, &10, Some(serial(90)))),
            None,
            |a, b| a == b,
        ));
    }

    #[test]
    fn rejects_mismatched_surface() {
        let mut history = VecDeque::new();
        push(&mut history, 1, 10, 100);
        assert!(!validate_token(
            &history,
            &1,
            serial(100),
            Some(&11),
            Some((&1, &10, Some(serial(90)))),
            None,
            |a, b| a == b,
        ));
    }

    #[test]
    fn rejects_stale_serial_after_another_client_received_input() {
        let mut history = VecDeque::new();
        push(&mut history, 1, 10, 100);
        push(&mut history, 2, 20, 105);
        assert!(!validate_token(
            &history,
            &1,
            serial(100),
            Some(&10),
            Some((&2, &20, Some(serial(105)))),
            None,
            |a, b| a == b,
        ));
    }

    #[test]
    fn accepts_keyboard_serial_while_focused_even_after_osk_touch_up() {
        // Launcher's home surface (10) holds keyboard focus while an OSK key
        // release hits the launcher's OSK surface (11).
        let mut history = VecDeque::new();
        push(&mut history, 1, 10, 100);
        push(&mut history, 1, 11, 101);
        assert!(validate_token(
            &history,
            &1,
            serial(100),
            Some(&10),
            Some((&1, &10, Some(serial(90)))),
            None,
            |a, b| a == b,
        ));
    }

    #[test]
    fn accepts_exact_enter_serial_while_focused() {
        let history = VecDeque::new();
        assert!(validate_token(
            &history,
            &1,
            serial(50),
            Some(&10),
            Some((&1, &10, Some(serial(50)))),
            None,
            |a, b| a == b,
        ));
        assert!(!validate_token(
            &history,
            &1,
            serial(51),
            Some(&10),
            Some((&1, &10, Some(serial(50)))),
            None,
            |a, b| a == b,
        ));
    }
}
