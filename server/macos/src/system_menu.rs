use ironrdp_rail::{SystemCommand, SystemCommandPdu};
use ironrdp_server::{KeyboardEvent, MouseButton, MouseEvent};

use super::{Controller, RemoteWindow};
use crate::native::menu::{MenuBar, MenuItem, Strip};
use crate::native::{Bounds, Capture, NativeWindow};

// CoreGraphics reserves zero for kCGNullWindowID.
pub(super) const WINDOW_ID: u32 = 0;

#[derive(Clone, Copy)]
enum Entry {
    Command(SystemCommand),
    Quit,
}

// English Windows system menu labels and their access-key scan codes.
const COMMANDS: [(Entry, &str, u8); 7] = [
    (Entry::Command(SystemCommand::Restore), "R\u{332}estore", 0x13),
    (Entry::Command(SystemCommand::Move), "M\u{332}ove", 0x32),
    (Entry::Command(SystemCommand::Size), "S\u{332}ize", 0x1f),
    (Entry::Command(SystemCommand::Minimize), "Min\u{332}imize", 0x31),
    (Entry::Command(SystemCommand::Maximize), "Max\u{332}imize", 0x2d),
    (Entry::Command(SystemCommand::Close), "C\u{332}lose", 0x2e),
    (Entry::Quit, "Q\u{332}uit", 0x10),
];

pub(super) struct SystemMenu {
    pub(super) window: NativeWindow,
    pub(super) owner: u32,
    strip: Strip,
    pressed: Option<usize>,
    dirty: bool,
}

pub(super) enum Action {
    Keep,
    Dismiss,
    Execute(SystemCommandPdu),
    Quit(i32),
}

impl SystemMenu {
    pub(super) fn new(
        controller: &Controller,
        owner: &RemoteWindow,
        point: Option<(i32, i32)>,
        local_move: bool,
    ) -> Self {
        let (x, y) = point.unwrap_or_else(|| {
            (
                owner.displayed.x,
                owner.displayed.y.saturating_add_unsigned(owner.scale.length(24)),
            )
        });
        let maximized = owner.restore.is_some_and(|r| r.maximized);
        let minimized = owner.native.minimized;
        let can_quit = controller.can_terminate(owner.native.pid);
        let menu = MenuBar {
            pid: owner.native.pid,
            window: Some(owner.native.id),
            zoom: None,
            items: COMMANDS
                .iter()
                .map(|&(entry, title, _)| MenuItem {
                    title: if point.is_none() || controller.keyboard_cues {
                        title.into()
                    } else {
                        title.replace('\u{332}', "")
                    },
                    width: 160,
                    enabled: match entry {
                        Entry::Command(SystemCommand::Restore) => minimized || owner.restore.is_some(),
                        Entry::Command(SystemCommand::Move | SystemCommand::Size) => {
                            local_move && !minimized && !maximized
                        }
                        Entry::Command(SystemCommand::Minimize) => !minimized,
                        Entry::Command(SystemCommand::Maximize) => !maximized,
                        Entry::Command(_) => true,
                        Entry::Quit => can_quit,
                    },
                })
                .collect(),
            selected: None,
        };
        let width = owner.scale.length(160);
        let strip = Strip::new(&menu, width, owner.scale);
        let bounds = controller.layout.reachable(
            Bounds {
                x,
                y,
                width,
                height: strip.height,
            },
            owner.monitor,
            controller.client_area,
        );
        Self {
            window: NativeWindow {
                id: WINDOW_ID,
                pid: owner.native.pid,
                owner: Some(owner.native.id),
                layer: i64::MAX,
                bounds,
                minimized: false,
                title: None,
            },
            owner: owner.rail_id,
            strip,
            pressed: None,
            dirty: true,
        }
    }

    pub(super) fn capture(&mut self, window: &mut RemoteWindow) -> anyhow::Result<Option<Capture>> {
        if window.cloaked() {
            return Ok(None);
        }
        if !self.dirty && window.surface.is_some() {
            return Ok(window.pending_frame.take());
        }
        let bgra = self.strip.render()?;
        self.dirty = false;
        window.pending_frame = None;
        let Bounds { width, height, .. } = self.window.bounds;
        Ok(Some(Capture {
            id: WINDOW_ID,
            width,
            height,
            bgra,
        }))
    }

    fn select(&mut self, index: Option<usize>) {
        let selected = index.map(|i| (i, self.strip.labels[i]));
        if self.strip.menu.selected != selected {
            self.strip.menu.selected = selected;
            self.dirty = true;
        }
    }

    fn execute(&self, index: usize) -> Action {
        match COMMANDS[index].0 {
            Entry::Command(command) => Action::Execute(SystemCommandPdu {
                window_id: self.owner,
                command,
            }),
            Entry::Quit => Action::Quit(self.window.pid),
        }
    }

    pub(super) fn keyboard(&mut self, event: &KeyboardEvent) -> Action {
        let KeyboardEvent::Pressed {
            code,
            extended,
            extended1,
        } = *event
        else {
            return Action::Keep;
        };
        if !extended
            && !extended1
            && let Some(i) = COMMANDS.iter().position(|&(_, _, key)| key == code)
            && self.strip.menu.items[i].enabled
        {
            return self.execute(i);
        }
        let selected = self.strip.menu.selected.map(|(i, _)| i);
        match code {
            0x01 => Action::Dismiss,
            0x1c => selected.map_or(Action::Keep, |i| self.execute(i)),
            0x48 | 0x50 => {
                let count = COMMANDS.len();
                let down = code == 0x50;
                let current = selected.unwrap_or(if down { count - 1 } else { 0 });
                let next = (1..=count)
                    .map(|step| (current + if down { step } else { count - step }) % count)
                    .find(|&i| self.strip.menu.items[i].enabled);
                self.select(next);
                Action::Keep
            }
            _ => Action::Keep,
        }
    }

    pub(super) fn mouse(&mut self, event: &MouseEvent, (x, y): (i32, i32)) -> Action {
        let bounds = self.window.bounds;
        let index = self.strip.labels.iter().position(|label| {
            (bounds.x..bounds.x.saturating_add_unsigned(bounds.width)).contains(&x)
                && (label.y..label.y.saturating_add_unsigned(label.height)).contains(&(y - bounds.y))
        });
        let enabled = index.filter(|&i| self.strip.menu.items[i].enabled);
        self.select(enabled);
        match event {
            MouseEvent::Button { pressed: true, .. } if index.is_none() => Action::Dismiss,
            MouseEvent::Button {
                button: MouseButton::Left,
                pressed: true,
                ..
            } => {
                self.pressed = enabled;
                Action::Keep
            }
            MouseEvent::Button {
                button: MouseButton::Left,
                pressed: false,
                ..
            } => {
                let pressed = self.pressed.take();
                enabled
                    .filter(|&i| pressed == Some(i))
                    .map_or(Action::Keep, |i| self.execute(i))
            }
            _ => Action::Keep,
        }
    }
}
