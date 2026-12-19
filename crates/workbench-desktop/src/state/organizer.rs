//! A collection stores stable project exchange IDs and independent item notes.
use super::{AppState, ToastLevel};
use gpui_kit::*;
use serde::{Deserialize, Serialize};
use workbench_core::ExchangeId;

#[derive(Default, Clone, Serialize, Deserialize)]
pub(crate) struct Collection {
    pub name: String,
    pub items: Vec<Item>,
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Item {
    pub id: i64,
    pub note: String,
}

#[derive(Default)]
pub(crate) struct OrganizerState {
    pub collections: Vec<Collection>,
    pub selected: usize,
    pub revision: u64,
}

impl AppState {
    pub fn edit_collection(
        &mut self,
        index: Option<usize>,
        name: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let name = name.trim();
        if name.is_empty()
            || self
                .organizer
                .collections
                .iter()
                .enumerate()
                .any(|(i, c)| Some(i) != index && c.name == name)
        {
            self.toast(ToastLevel::Warning, "Enter a unique collection name.", cx);
            return false;
        }
        let list = &mut self.organizer.collections;
        if let Some(i) = index {
            let Some(c) = list.get_mut(i) else {
                return false;
            };
            c.name = name.into();
        } else {
            self.organizer.selected = list.len();
            list.push(Collection {
                name: name.into(),
                ..Default::default()
            });
        }
        self.save_organizer(cx);
        true
    }

    pub fn add_to_collection(&mut self, index: usize, id: ExchangeId, cx: &mut Context<Self>) {
        let Some(c) = self.organizer.collections.get_mut(index) else {
            return;
        };
        if c.items.iter().any(|x| x.id == id.as_i64()) {
            self.toast(ToastLevel::Info, "Exchange already in this collection.", cx);
            return;
        }
        c.items.insert(
            0,
            Item {
                id: id.as_i64(),
                note: String::new(),
            },
        );
        self.organizer.selected = index;
        let message = format!("Added #{id} to {}.", c.name);
        self.save_organizer(cx);
        self.toast(ToastLevel::Success, message, cx);
    }

    pub fn save_organizer(&mut self, cx: &mut Context<Self>) {
        self.organizer.revision += 1;
        self.persist(
            "organizer",
            "collections",
            self.organizer.collections.clone(),
            cx,
        );
    }
}
