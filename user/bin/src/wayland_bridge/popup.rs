//! xdg_positioner and xdg_popup. A popup is part of its toplevel's SWS scene,
//! whose window grows to hold it. SWS does not say where an ordinary window is,
//! so only a popup of a window that fills its place is kept inside of it.
use super::*;

/// Edges that `xdg_positioner` anchors and gravities name, as (x, y) in halves
/// of the extent: 0 is the left or top edge, 1 the middle, 2 the right or bottom.
fn edge(value: u32) -> Result<(i32, i32), &'static str> {
    Ok(match value {
        0 => (1, 1),
        1 => (1, 0),
        2 => (1, 2),
        3 => (0, 1),
        4 => (2, 1),
        5 => (0, 0),
        6 => (0, 2),
        7 => (2, 0),
        8 => (2, 2),
        _ => return Err("Invalid positioner edge"),
    })
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Positioner {
    size: (i32, i32),
    /// x, y, width, height in the parent's window geometry.
    anchor_rect: (i32, i32, i32, i32),
    anchor: (i32, i32),
    gravity: (i32, i32),
    offset: (i32, i32),
}

impl Positioner {
    fn new() -> Self {
        Self {
            size: (0, 0),
            anchor_rect: (0, 0, 0, 0),
            anchor: (1, 1),
            gravity: (1, 1),
            offset: (0, 0),
        }
    }

    /// The popup's window geometry relative to its parent's.
    fn place(&self) -> (i32, i32, i32, i32) {
        let axis = |start: i32, extent: i32, anchor: i32, gravity: i32, size: i32, offset: i32| {
            // A gravity toward the right puts the popup's left edge on the anchor.
            let point = i64::from(start) + i64::from(extent) * i64::from(anchor) / 2;
            let edge = point - i64::from(size) * i64::from(2 - gravity) / 2 + i64::from(offset);
            edge.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i32
        };
        let (x, y, width, height) = self.anchor_rect;
        (
            axis(
                x,
                width,
                self.anchor.0,
                self.gravity.0,
                self.size.0,
                self.offset.0,
            ),
            axis(
                y,
                height,
                self.anchor.1,
                self.gravity.1,
                self.size.1,
                self.offset.1,
            ),
            self.size.0,
            self.size.1,
        )
    }
}

impl WaylandBridge {
    pub(super) fn create_positioner(
        &mut self,
        payload: &[u8],
    ) -> Result<Vec<WaylandMessage>, &'static str> {
        let id = self.scene_new_id(payload)?;
        self.add_object(id, String::from("xdg_positioner"));
        self.positioners.insert(id, Positioner::new());
        Ok(Vec::new())
    }

    pub(super) fn handle_positioner_message(
        &mut self,
        id: u32,
        opcode: u16,
        payload: &[u8],
    ) -> Result<Vec<WaylandMessage>, &'static str> {
        if opcode == 0 {
            self.positioners.remove(&id);
            return Ok(self.delete_scene_object(id));
        }
        let int = |index: usize| Self::parse_i32(payload, index * 4).ok_or("Short positioner");
        let positioner = self.positioners.get_mut(&id).ok_or("Unknown positioner")?;
        match opcode {
            1 => {
                let size = (int(0)?, int(1)?);
                if size.0 <= 0 || size.1 <= 0 {
                    return Err("Invalid positioner size");
                }
                positioner.size = size;
            }
            2 => {
                let rect = (int(0)?, int(1)?, int(2)?, int(3)?);
                if rect.2 < 0 || rect.3 < 0 {
                    return Err("Invalid positioner anchor rectangle");
                }
                positioner.anchor_rect = rect;
            }
            3 => positioner.anchor = edge(int(0)? as u32)?,
            4 => positioner.gravity = edge(int(0)? as u32)?,
            5 => {} // set_constraint_adjustment
            6 => positioner.offset = (int(0)?, int(1)?),
            _ => return Err("Unknown positioner request"),
        }
        Ok(Vec::new())
    }

    pub(super) fn create_popup(
        &mut self,
        xdg_surface_id: u32,
        payload: &[u8],
    ) -> Result<Vec<WaylandMessage>, &'static str> {
        let id = self.scene_new_id(payload)?;
        let parent = Self::parse_u32(payload, 4).ok_or("Missing popup parent")?;
        let positioner = Self::parse_u32(payload, 8)
            .and_then(|id| self.positioners.get(&id))
            .ok_or("Unknown positioner")?;
        let mut geometry = positioner.place();
        let parent = self
            .xdg_shell_manager
            .get_xdg_surface(parent)
            .ok_or("Unknown popup parent")?
            .wl_surface_id;
        self.slide_into_managed_window(parent, &mut geometry);
        let surface_id = self
            .xdg_shell_manager
            .get_xdg_surface(xdg_surface_id)
            .ok_or("XDG surface not found")?
            .wl_surface_id;
        let surface = self
            .surface_manager
            .get_surface_mut(surface_id)
            .filter(|surface| surface.role.is_none())
            .ok_or("Surface already has a role")?;
        surface.set_role(surface::SurfaceRole::XdgPopup);
        self.scene.attach_popup(surface_id, parent)?;
        self.xdg_shell_manager
            .get_xdg_surface_mut(xdg_surface_id)
            .unwrap()
            .popup = Some(xdg_shell::XdgPopup {
            xdg_popup_id: id,
            parent,
            geometry,
            grabbed: false,
        });
        self.add_object(id, String::from("xdg_popup"));
        Ok(Vec::new())
    }

    pub(super) fn handle_popup_message(
        &mut self,
        id: u32,
        opcode: u16,
        _payload: &[u8],
    ) -> Result<Vec<WaylandMessage>, &'static str> {
        let surface = self
            .xdg_shell_manager
            .popup_surface_mut(id)
            .ok_or("Unknown popup")?;
        match opcode {
            0 => {
                let surface_id = surface.wl_surface_id;
                surface.popup = None;
                surface.last_configure_serial = None;
                self.unmap_popup(surface_id)?;
                Ok(self.delete_scene_object(id))
            }
            1 => {
                surface.popup.as_mut().unwrap().grabbed = true;
                Ok(Vec::new())
            }
            _ => Err("Unknown popup request"),
        }
    }

    fn unmap_popup(&mut self, surface_id: u32) -> Result<(), &'static str> {
        let before = self.scene.references();
        if let Some(surface) = self.surface_manager.get_surface_mut(surface_id) {
            surface.role = None;
        }
        let callbacks = self.scene.take_own_callbacks(surface_id);
        self.discard_callbacks(callbacks);
        if self.pointer_surface == Some(surface_id) {
            self.pointer_surface = None;
        }
        if let Some(root) = self.scene.detach(surface_id) {
            self.publish_scene(root)?;
        }
        self.collect_scene_buffers(before)
    }

    fn geometry_of(&self, surface_id: u32) -> Option<(i32, i32, i32, i32)> {
        self.xdg_shell_manager
            .get_by_wl_surface(surface_id)?
            .geometry
    }

    /// SWS fits the scene of a maximized or fullscreen window to its place, so
    /// a popup that made the scene larger would shrink the window.
    fn slide_into_managed_window(&self, parent: u32, popup: &mut (i32, i32, i32, i32)) {
        let root = self.scene.root(parent);
        if !self.is_managed(root) {
            return;
        }
        let Some((left, top, width, height)) = self.geometry_of(root).or_else(|| {
            let (width, height) = self.scene.size(root)?;
            Some((0, 0, width, height))
        }) else {
            return;
        };
        let offset = self.scene.offset(parent);
        let own = self.geometry_of(parent).map_or((0, 0), |g| (g.0, g.1));
        let origin = (offset.0 + own.0, offset.1 + own.1);
        let slide = |at: i32, size: i32, origin: i32, start: i32, extent: i32| {
            let start = start - origin;
            at.min(start + extent - size).max(start)
        };
        popup.0 = slide(popup.0, popup.2, origin.0, left, width);
        popup.1 = slide(popup.1, popup.3, origin.1, top, height);
    }

    /// Put a popup where its positioner and both window geometries want it.
    pub(super) fn place_popup(&mut self, surface_id: u32) {
        let Some((parent, position)) = self
            .xdg_shell_manager
            .get_by_wl_surface(surface_id)
            .and_then(|surface| surface.popup.as_ref())
            .map(|popup| (popup.parent, popup.geometry))
        else {
            return;
        };
        let origin = |id| self.geometry_of(id).map_or((0, 0), |g| (g.0, g.1));
        let (parent, own) = (origin(parent), origin(surface_id));
        let _ = self.scene.position(
            surface_id,
            parent.0.saturating_add(position.0).saturating_sub(own.0),
            parent.1.saturating_add(position.1).saturating_sub(own.1),
        );
    }

    /// The first configure sequence of a popup, or nothing if it had one.
    pub(super) fn popup_initial_configure(&mut self, surface_id: u32) -> Vec<WaylandMessage> {
        let Some((xdg_id, popup_id, (x, y, width, height))) = self
            .xdg_shell_manager
            .get_by_wl_surface(surface_id)
            .filter(|surface| surface.last_configure_serial.is_none())
            .and_then(|surface| {
                let popup = surface.popup.as_ref()?;
                Some((surface.xdg_surface_id, popup.xdg_popup_id, popup.geometry))
            })
        else {
            return Vec::new();
        };
        let serial = self.allocate_serial();
        self.xdg_shell_manager
            .get_xdg_surface_mut(xdg_id)
            .unwrap()
            .last_configure_serial = Some(serial);
        let mut popup = WaylandMessage::new(popup_id, xdg_shell::xdg_popup_event::CONFIGURE);
        for value in [x, y, width, height] {
            popup.add_arg(WaylandArg::Int(value));
        }
        let mut configure = WaylandMessage::new(xdg_id, xdg_shell::xdg_surface_event::CONFIGURE);
        configure.add_arg(WaylandArg::Uint(serial));
        Vec::from([popup, configure])
    }

    pub(super) fn popup_grab_active(&self) -> bool {
        self.xdg_shell_manager
            .popups()
            .any(|(_, popup)| popup.grabbed)
    }

    /// Ask the client to close its grabbing popups, the innermost first.
    pub(super) fn dismiss_popups(&mut self) {
        let mut popups: Vec<_> = self
            .xdg_shell_manager
            .popups()
            .filter(|(_, popup)| popup.grabbed)
            .map(|(surface, popup)| (self.scene.depth(surface), popup.xdg_popup_id))
            .collect();
        popups.sort_unstable_by(|a, b| b.cmp(a));
        self.queue_input_messages(
            popups
                .into_iter()
                .map(|(_, id)| WaylandMessage::new(id, xdg_shell::xdg_popup_event::POPUP_DONE))
                .collect(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(values: &[i32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_ne_bytes()).collect()
    }

    #[test]
    fn positioner_places_every_edge() {
        let mut positioner = Positioner::new();
        positioner.size = (30, 40);
        positioner.anchor_rect = (100, 200, 10, 20);
        // Below a menu button, aligned with its left edge.
        positioner.anchor = edge(6).unwrap();
        positioner.gravity = edge(8).unwrap();
        assert_eq!(positioner.place(), (100, 220, 30, 40));
        // To the left, growing up.
        positioner.anchor = edge(7).unwrap();
        positioner.gravity = edge(5).unwrap();
        positioner.offset = (1, -2);
        assert_eq!(positioner.place(), (81, 158, 30, 40));
        // Centered on the rectangle.
        positioner.anchor = edge(0).unwrap();
        positioner.gravity = edge(0).unwrap();
        positioner.offset = (0, 0);
        assert_eq!(positioner.place(), (90, 190, 30, 40));
        assert!(edge(9).is_err());
    }

    #[test]
    fn popup_joins_the_parent_scene_at_its_window_geometry() {
        let mut bridge = WaylandBridge::new_client(1).unwrap();
        for (surface, xdg) in [(10, 20), (11, 21)] {
            bridge.add_object(surface, String::from("wl_surface"));
            bridge.surface_manager.create_surface(surface);
            bridge.scene.create(surface);
            bridge
                .handle_xdg_wm_base_message(2, &message(&[xdg, surface as i32]))
                .unwrap();
        }
        bridge
            .handle_xdg_surface_message(20, 1, &message(&[30]))
            .unwrap();
        // The parent draws a 25 pixel shadow, the popup one of 5.
        bridge
            .handle_xdg_surface_message(20, 3, &message(&[25, 25, 100, 100]))
            .unwrap();
        bridge.create_positioner(&message(&[40])).unwrap();
        bridge
            .handle_positioner_message(40, 1, &message(&[8, 8]))
            .unwrap();
        bridge
            .handle_positioner_message(40, 2, &message(&[60, 70, 1, 1]))
            .unwrap();
        bridge
            .handle_positioner_message(40, 3, &message(&[5]))
            .unwrap();
        bridge
            .handle_positioner_message(40, 4, &message(&[8]))
            .unwrap();
        bridge
            .handle_xdg_surface_message(21, 2, &message(&[31, 20, 40]))
            .unwrap();
        assert!(bridge.create_popup(21, &message(&[32, 20, 40])).is_err());
        bridge
            .handle_xdg_surface_message(21, 3, &message(&[5, 5, 8, 8]))
            .unwrap();

        let configure = bridge.popup_initial_configure(11);
        assert_eq!(configure.len(), 2);
        assert_eq!(configure[0].header.object_id, 31);
        assert_eq!(configure[1].header.object_id, 21);
        assert!(bridge.popup_initial_configure(11).is_empty());

        let buffer = |id, size| {
            Some(Some(scene::Buffer {
                id,
                width: size,
                height: size,
            }))
        };
        bridge.scene.commit(10, buffer(1, 150), Vec::new()).unwrap();
        bridge.place_popup(11);
        assert_eq!(
            bridge.scene.commit(11, buffer(2, 18), Vec::new()).unwrap(),
            Some(10)
        );
        let mut commit = bridge.scene.scene(10, 1, 1).unwrap();
        assert_eq!(commit.layers.len(), 1);
        let shift = bridge
            .scene
            .join_popups(10, &mut commit, (0, 0), false)
            .unwrap();
        assert_eq!(shift, (0, 0));
        let popup = commit.layers[1];
        assert_eq!((popup.surface_id, popup.x, popup.y), (11, 80, 90));
        assert_eq!((commit.width, commit.height), (150, 150));
        assert_eq!(bridge.scene.hit(10, 85, 95), Some((11, 5, 5)));
        assert_eq!(bridge.scene.hit(10, 5, 5), Some((10, 5, 5)));

        // Past the left edge the popup pushes the window's contents.
        bridge.scene.position(11, -30, 140).unwrap();
        let mut commit = bridge.scene.scene(10, 1, 1).unwrap();
        let shift = bridge
            .scene
            .join_popups(10, &mut commit, (0, 0), false)
            .unwrap();
        assert_eq!(shift, (30, 0));
        assert_eq!((commit.origin_x, commit.origin_y), (-30, 0));
        assert_eq!((commit.width, commit.height), (180, 158));
        assert_eq!((commit.layers[0].x, commit.layers[1].x), (30, 0));
        assert_eq!(bridge.scene.hit(10, -28, 141), Some((11, 2, 1)));

        // A maximized window cannot grow.
        let mut commit = bridge.scene.scene(10, 1, 1).unwrap();
        let body = (commit.width, commit.height);
        bridge.scene.position(11, -2, body.1 as i32 - 5).unwrap();
        let shift = bridge
            .scene
            .join_popups(10, &mut commit, (0, 0), true)
            .unwrap();
        assert_eq!((shift, (commit.width, commit.height)), ((0, 0), body));
        let cut = commit.layers[1];
        assert_eq!((cut.x, cut.height, commit.popup_layers), (0, 5, 1));
        assert_eq!((cut.source_x, cut.source_height), (2 * 256, 5 * 256));
        bridge
            .xdg_shell_manager
            .get_xdg_surface_mut(20)
            .unwrap()
            .toplevel
            .as_mut()
            .unwrap()
            .maximized = true;
        let mut place = (-10, 97, 8, 8);
        bridge.slide_into_managed_window(10, &mut place);
        assert_eq!(place, (0, 92, 8, 8));

        assert!(!bridge.popup_grab_active());
        bridge
            .handle_popup_message(31, 1, &message(&[1, 1]))
            .unwrap();
        assert!(bridge.popup_grab_active());
        bridge.dismiss_popups();
        assert_eq!(bridge.input_event_queue.lock()[0].header.object_id, 31);
        bridge.scene.forget_buffer(10);
        bridge.handle_popup_message(31, 0, &[]).unwrap();
        assert!(!bridge.popup_grab_active());
        assert!(!bridge.objects.contains_key(&31));
    }
}
