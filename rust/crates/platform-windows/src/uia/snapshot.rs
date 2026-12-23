use std::mem::ManuallyDrop;

use super::UiaNode;
use pincer_core::snapshot_store::{SnapshotPayload, SnapshotStore};
use windows::core::Interface;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::UI::Accessibility::{IAccessible, IUIAutomationElement};

pub type Snapshots = SnapshotStore<UiaSnapshot>;

#[derive(Debug)]
pub struct RetainedElement {
    ptr: usize,
    pub kind: SnapshotKind,
    pub center: (i32, i32),
    pub rect: Option<(i32, i32, i32, i32)>,
    pub msaa_role: Option<i32>,
}

impl RetainedElement {
    pub fn as_ptr(&self) -> usize {
        self.ptr
    }

    pub fn is_uia(&self) -> bool {
        self.kind == SnapshotKind::Uia
    }

    /// The element as a get_window_state row shows it, `[5] Button "OK"`, for a
    /// result to say what it acted on, and its `[x, y, width, height]` on the
    /// screen now, if it has one. Asks the app, so it can block.
    pub fn describe_live(&self, index: usize) -> (String, Option<[i32; 4]>) {
        let (role, name, place) = unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            match self.kind {
                SnapshotKind::Uia => {
                    let element =
                        ManuallyDrop::new(IUIAutomationElement::from_raw(self.ptr as *mut _));
                    let role = element.CurrentControlType().map_or(0, |kind| kind.0);
                    let place = element.CurrentBoundingRectangle().map(|at| {
                        let (width, height) = (at.right - at.left, at.bottom - at.top);
                        [at.left, at.top, width, height]
                    });
                    let name = element.CurrentName();
                    (super::control_type_name(role), name, place)
                }
                SnapshotKind::Msaa => {
                    let element = ManuallyDrop::new(IAccessible::from_raw(self.ptr as *mut _));
                    let own = windows::core::VARIANT::from(0_i32); // CHILDID_SELF
                    let [mut x, mut y, mut width, mut height] = [0; 4];
                    let place = element
                        .accLocation(&mut x, &mut y, &mut width, &mut height, &own)
                        .map(|()| [x, y, width, height]);
                    let role = crate::msaa::role_to_control_type(self.msaa_role.unwrap_or(0));
                    (role, element.get_accName(&own), place)
                }
            }
        };
        let name = name.unwrap_or_default().to_string();
        let shown = match name.trim() {
            "" => format!("[{index}] {role}"),
            name => format!(
                "[{index}] {role} \"{}\"",
                pincer_core::untrusted_text::inline_clipped(name, 60)
            ),
        };
        let place = place
            .ok()
            .filter(|[_, _, width, height]| *width > 0 && *height > 0);
        (shown, place)
    }

    pub fn focus_element(&self) -> anyhow::Result<()> {
        if !self.is_uia() {
            anyhow::bail!("element is an MSAA element, not a UIA element");
        }
        let element = unsafe { IUIAutomationElement::from_raw(self.ptr as *mut _) };
        let result = unsafe { element.SetFocus() };
        std::mem::forget(element);
        result.map_err(|e| anyhow::anyhow!("UIA SetFocus failed: {e}"))
    }

    pub fn element_has_keyboard_focus(&self) -> Option<bool> {
        if !self.is_uia() {
            return None;
        }
        let element = unsafe { IUIAutomationElement::from_raw(self.ptr as *mut _) };
        let focused = unsafe { element.CurrentHasKeyboardFocus() }
            .ok()
            .map(|value| value.as_bool());
        std::mem::forget(element);
        focused
    }
}

impl Clone for RetainedElement {
    fn clone(&self) -> Self {
        if self.ptr != 0 {
            unsafe {
                match self.kind {
                    SnapshotKind::Uia => {
                        let iface = IUIAutomationElement::from_raw(self.ptr as *mut _);
                        let dup = iface.clone();
                        std::mem::forget(iface);
                        std::mem::forget(dup);
                    }
                    SnapshotKind::Msaa => {
                        let iface = IAccessible::from_raw(self.ptr as *mut _);
                        let dup = iface.clone();
                        std::mem::forget(iface);
                        std::mem::forget(dup);
                    }
                }
            }
        }
        Self {
            ptr: self.ptr,
            kind: self.kind,
            center: self.center,
            rect: self.rect,
            msaa_role: self.msaa_role,
        }
    }
}

impl Drop for RetainedElement {
    fn drop(&mut self) {
        if self.ptr != 0 {
            unsafe {
                match self.kind {
                    SnapshotKind::Uia => drop(IUIAutomationElement::from_raw(self.ptr as *mut _)),
                    SnapshotKind::Msaa => drop(IAccessible::from_raw(self.ptr as *mut _)),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotKind {
    Uia,
    Msaa,
}

pub struct UiaSnapshot {
    elements: Vec<RetainedElement>,
}

impl UiaSnapshot {
    pub fn from_nodes(nodes: &[UiaNode], kind: SnapshotKind) -> Self {
        Self {
            elements: nodes
                .iter()
                .filter(|node| node.element_index.is_some())
                .map(|node| RetainedElement {
                    ptr: node.element_ptr,
                    kind,
                    center: (node.center_x, node.center_y),
                    rect: node.rect,
                    msaa_role: node.msaa_role,
                })
                .collect(),
        }
    }
}

impl SnapshotPayload for UiaSnapshot {
    type Element = RetainedElement;

    fn len(&self) -> usize {
        self.elements.len()
    }

    fn retain(&self, index: usize) -> Option<Self::Element> {
        self.elements
            .get(index)
            .filter(|element| element.ptr != 0)
            .cloned()
    }
}

#[cfg(test)]
#[path = "snapshot_uaf_repro.rs"]
mod snapshot_uaf_repro;
