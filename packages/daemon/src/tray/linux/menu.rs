//! Flat com.canonical.dbusmenu exported by the daemon's StatusNotifierItem.
use super::super::{CONFIRM_LABEL, OPEN_LABEL, STOP_LABEL};
use std::collections::HashMap;
use tokio::sync::mpsc;
use zbus::{
    OwnedVariant, Variant, fdo,
    object_server::{InterfaceRef, SignalEmitter},
};

const ROOT: i32 = 0;
const TITLE: i32 = 1;
const OPEN: i32 = 2;
const STOP: i32 = 3;
const CONFIRM: i32 = 4;
const ITEMS: [i32; 4] = [TITLE, OPEN, STOP, CONFIRM];
type Properties = HashMap<&'static str, Variant<'static>>;
type Layout = (i32, Properties, Vec<Variant<'static>>);

#[derive(Debug, PartialEq)]
pub(super) enum Action {
    Open,
    Stop,
    Confirm,
}

pub(super) struct Menu {
    title: String,
    armed: bool,
    revision: u32,
    actions: mpsc::UnboundedSender<Action>,
}

impl Menu {
    pub(super) fn new(title: &str, actions: mpsc::UnboundedSender<Action>) -> Self {
        Self {
            title: title.replace('_', "__"),
            armed: false,
            revision: 1,
            actions,
        }
    }

    pub(super) async fn set_armed(menu: &InterfaceRef<Self>, armed: bool) -> zbus::Result<()> {
        let revision = {
            let mut state = menu.get_mut().await;
            state.armed = armed;
            state.revision = state.revision.wrapping_add(1);
            state.revision
        };
        Self::layout_updated(menu.signal_emitter(), revision, ROOT).await
    }

    fn properties(&self, id: i32, names: &[&str]) -> fdo::Result<Properties> {
        let wants = |name| names.is_empty() || names.contains(&name);
        let mut props = Properties::new();
        if id == ROOT {
            if wants("children-display") {
                props.insert("children-display", "submenu".into());
            }
            return Ok(props);
        }
        let (label, enabled, visible) = match id {
            TITLE => (self.title.as_str(), false, true),
            OPEN => (OPEN_LABEL, true, true),
            STOP => (STOP_LABEL, !self.armed, true),
            CONFIRM => (CONFIRM_LABEL, true, self.armed),
            _ => return Err(fdo::Error::InvalidArgs("Unknown menu item".into())),
        };
        if wants("label") {
            props.insert("label", label.to_owned().into());
        }
        if wants("enabled") {
            props.insert("enabled", enabled.into());
        }
        if wants("visible") {
            props.insert("visible", visible.into());
        }
        Ok(props)
    }

    fn dispatch(&self, id: i32, event: &str) -> fdo::Result<()> {
        if !(ROOT..=CONFIRM).contains(&id) {
            return Err(fdo::Error::InvalidArgs("Unknown menu item".into()));
        }
        if event == "clicked" {
            // Batched events must not activate a hidden confirmation in the same click.
            let action = match id {
                OPEN => Action::Open,
                STOP if !self.armed => Action::Stop,
                CONFIRM if self.armed => Action::Confirm,
                _ => return Ok(()),
            };
            self.actions
                .send(action)
                .map_err(|_| fdo::Error::Failed("Tray closed".into()))?;
        }
        Ok(())
    }
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl Menu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "normal"
    }

    #[zbus(property)]
    fn text_direction(&self) -> &str {
        "ltr"
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<&str> {
        Vec::new()
    }

    fn get_layout(&self, parent: i32, depth: i32, names: Vec<&str>) -> fdo::Result<(u32, Layout)> {
        let props = self.properties(parent, &names)?;
        let mut children = Vec::new();
        if parent == ROOT && depth != 0 {
            for id in ITEMS {
                let leaf: Layout = (id, self.properties(id, &names)?, Vec::new());
                children.push(leaf.into());
            }
        }
        Ok((self.revision, (parent, props, children)))
    }

    fn get_group_properties(&self, ids: Vec<i32>, names: Vec<&str>) -> Vec<(i32, Properties)> {
        let ids = if ids.is_empty() { &ITEMS[..] } else { &ids };
        ids.iter()
            .filter_map(|&id| Some((id, self.properties(id, &names).ok()?)))
            .collect()
    }

    fn get_property(&self, id: i32, name: &str) -> fdo::Result<Variant<'static>> {
        self.properties(id, &[name])?
            .remove(name)
            .ok_or_else(|| fdo::Error::UnknownProperty(name.into()))
    }

    fn event(&self, id: i32, event: &str, _data: OwnedVariant, _time: u32) -> fdo::Result<()> {
        self.dispatch(id, event)
    }

    fn event_group(&self, events: Vec<(i32, &str, OwnedVariant, u32)>) -> fdo::Result<Vec<i32>> {
        let mut errors = Vec::new();
        for (id, event, _, _) in &events {
            if self.dispatch(*id, event).is_err() {
                errors.push(*id);
            }
        }
        if errors.len() == events.len() {
            return Err(fdo::Error::InvalidArgs("No valid menu events".into()));
        }
        Ok(errors)
    }

    fn about_to_show(&self, id: i32) -> fdo::Result<bool> {
        if !(ROOT..=CONFIRM).contains(&id) {
            return Err(fdo::Error::InvalidArgs("Unknown menu item".into()));
        }
        Ok(false) // No lazily populated submenus.
    }

    fn about_to_show_group(&self, ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        let invalid = ids
            .into_iter()
            .filter(|&id| self.about_to_show(id).is_err())
            .collect();
        (Vec::new(), invalid)
    }

    #[zbus(signal)]
    async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batched_click_cannot_stop_without_a_visible_confirmation() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut menu = Menu::new("daemon", tx);
        let click = |id| (id, "clicked", OwnedVariant::from(0_i32), 0);
        assert_eq!(
            menu.event_group(vec![click(STOP), click(CONFIRM), click(42)])
                .unwrap(),
            [42]
        );
        assert_eq!(rx.try_recv().unwrap(), Action::Stop);
        assert!(rx.is_empty());
        menu.armed = true;
        menu.event_group(vec![click(STOP), click(CONFIRM)]).unwrap();
        assert_eq!(rx.try_recv().unwrap(), Action::Confirm);
        assert!(rx.is_empty());
    }
}
