//! StatusNotifierItem tray (ksni). The icon is the Grove logo (`assets/grove.svg`) drawn in
//! code, with a coloured badge per state, so no image decoder is needed.

use crate::model::{Aggregate, TrayState};
use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::StandardItem;
use ksni::{Icon, MenuItem, Status, ToolTip};
use std::sync::{Arc, OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Show,
    SyncNow,
    TogglePause,
    Quit,
}

pub struct GroveTray {
    agg: Aggregate,
    on_action: Arc<dyn Fn(Action) + Send + Sync>,
}

pub type TrayHandle = Handle<GroveTray>;

/// Starts the tray service. Fails when there is no D-Bus session. With `wait_for_host` a
/// missing StatusNotifier watcher/host is not an error: the item registers as soon as the
/// desktop's tray comes up (an autostarted app usually runs before Plasma's tray is ready).
pub fn spawn(
    on_action: Arc<dyn Fn(Action) + Send + Sync>,
    wait_for_host: bool,
) -> Result<TrayHandle, ksni::Error> {
    GroveTray {
        agg: Aggregate::default(),
        on_action,
    }
    .assume_sni_available(wait_for_host)
    .spawn()
}

/// Returns false when the tray service has ended (D-Bus connection lost).
pub fn set_state(handle: &TrayHandle, agg: &Aggregate) -> bool {
    let agg = agg.clone();
    handle
        .update(move |t| {
            if t.agg != agg {
                t.agg = agg;
            }
        })
        .is_some()
}

impl ksni::Tray for GroveTray {
    fn id(&self) -> String {
        "grove".into()
    }

    fn watcher_online(&self) {
        crate::log::line("tray: StatusNotifier watcher is online; icon registered");
    }

    fn watcher_offline(&self, reason: ksni::OfflineReason) -> bool {
        crate::log::line(&format!(
            "tray: StatusNotifier watcher offline ({reason:?}); waiting for it"
        ));
        true
    }

    fn title(&self) -> String {
        "Grove".into()
    }

    fn status(&self) -> Status {
        match self.agg.state {
            TrayState::Attention => Status::NeedsAttention,
            _ => Status::Active,
        }
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        icons(self.agg.state)
    }

    fn attention_icon_pixmap(&self) -> Vec<Icon> {
        icons(TrayState::Attention)
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: "Grove".into(),
            description: self.agg.text.clone(),
            icon_pixmap: icons(TrayState::Ok),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        (self.on_action)(Action::Show);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let online = self.agg.state != TrayState::Offline;
        let paused = self.agg.state == TrayState::Paused;
        let item = |label: &str, enabled: bool, a: Action| {
            StandardItem {
                label: label.into(),
                enabled,
                activate: Box::new(move |t: &mut Self| (t.on_action)(a)),
                ..Default::default()
            }
            .into()
        };
        vec![
            StandardItem {
                label: self.agg.text.clone(),
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            item("Open Grove", true, Action::Show),
            item("Sync now", online && !paused, Action::SyncNow),
            item(
                if paused { "Resume sync" } else { "Pause sync" },
                online,
                Action::TogglePause,
            ),
            MenuItem::Separator,
            item("Quit", true, Action::Quit),
        ]
    }
}

// ---- icon drawing ----------------------------------------------------------------------------

fn colour(s: TrayState) -> [u8; 3] {
    match s {
        TrayState::Ok => [0x2e, 0x9e, 0x5b],
        TrayState::Syncing => [0x2f, 0x7d, 0xd1],
        TrayState::Attention => [0xd9, 0x48, 0x3b],
        TrayState::Paused => [0x8a, 0x8f, 0x98],
        TrayState::Offline => [0x4a, 0x4f, 0x58],
    }
}

fn seg(px: f32, py: f32, a: (f32, f32), b: (f32, f32), half: f32) -> bool {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let t = (((px - a.0) * dx + (py - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    let (cx, cy) = (a.0 + t * dx, a.1 + t * dy);
    (px - cx).hypot(py - cy) <= half
}

/// Cubic Bezier stroke, approximated by line segments.
fn curve(px: f32, py: f32, p: [(f32, f32); 4], half: f32) -> bool {
    const N: usize = 12;
    let at = |t: f32| {
        let u = 1.0 - t;
        let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
        (
            a * p[0].0 + b * p[1].0 + c * p[2].0 + d * p[3].0,
            a * p[0].1 + b * p[1].1 + c * p[2].1 + d * p[3].1,
        )
    };
    (0..N).any(|i| {
        seg(
            px,
            py,
            at(i as f32 / N as f32),
            at((i + 1) as f32 / N as f32),
            half,
        )
    })
}

fn lerp(a: [u8; 3], b: [u8; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [0, 1, 2].map(|i| a[i] as f32 + (b[i] as f32 - a[i] as f32) * t)
}

/// The logo of `assets/grove.svg` (a tree drawn as a git graph) at a point of its 256x256 box:
/// colour, or `None` outside the rounded square.
fn logo(x: f32, y: f32) -> Option<[f32; 3]> {
    const LIGHT: [u8; 3] = [0xe9, 0xff, 0xf2];
    const DARK: [u8; 3] = [0x0e, 0x3d, 0x27];
    // Rounded square 8..248 with radius 56.
    let (qx, qy) = ((x - 128.0).abs() - 64.0, (y - 128.0).abs() - 64.0);
    if qx.max(0.0).hypot(qy.max(0.0)) > 56.0 {
        return None;
    }
    // Canopy: commits with a dark outline over everything else.
    for (cx, cy, r) in [
        (128.0, 70.0, 26.0),
        (82.0, 100.0, 20.0),
        (174.0, 86.0, 20.0),
    ] {
        let d = (x - cx).hypot(y - cy);
        if d <= r - 3.0 {
            return Some(lerp(
                [0xb6, 0xf5, 0xcf],
                [0x5f, 0xd9, 0x9a],
                (y - cy + r) / (2.0 * r),
            ));
        }
        if d <= r + 3.0 {
            return Some(DARK.map(f32::from));
        }
    }
    let branches = seg(x, y, (128.0, 212.0), (128.0, 92.0), 7.0)
        || curve(
            x,
            y,
            [(128.0, 170.0), (128.0, 140.0), (82.0, 142.0), (82.0, 112.0)],
            7.0,
        )
        || curve(
            x,
            y,
            [
                (128.0, 148.0),
                (128.0, 120.0),
                (174.0, 124.0),
                (174.0, 96.0),
            ],
            7.0,
        );
    if branches {
        return Some(LIGHT.map(f32::from));
    }
    let bg = lerp([0x1f, 0x7a, 0x4d], DARK, y / 256.0);
    if seg(x, y, (92.0, 212.0), (164.0, 212.0), 5.0) {
        // Roots at 55% opacity.
        return Some([0, 1, 2].map(|i| bg[i] + (LIGHT[i] as f32 - bg[i]) * 0.55));
    }
    Some(bg)
}

/// State badge in the lower right corner of the 32x32 box.
const BADGE: (f32, f32, f32) = (24.5, 24.5, 7.5);

/// Glyph in a 32x32 box, white on the coloured disc.
fn glyph(s: TrayState, x: f32, y: f32) -> bool {
    match s {
        TrayState::Ok => {
            seg(x, y, (9.0, 16.5), (14.0, 21.5), 1.6) || seg(x, y, (14.0, 21.5), (23.0, 11.0), 1.6)
        }
        TrayState::Syncing => {
            // Ring with a gap at the upper right, like a refresh symbol.
            let (dx, dy) = (x - 16.0, y - 16.0);
            let r = dx.hypot(dy);
            let gap = dx > 0.0 && dy < 0.0 && dx.abs() * 0.6 < dy.abs() * 1.6;
            (5.0..=8.0).contains(&r) && !gap
        }
        TrayState::Attention => {
            (14.4..=17.6).contains(&x) && (8.0..=18.0).contains(&y)
                || (x - 16.0).hypot(y - 22.5) <= 2.0
        }
        TrayState::Paused => {
            (10.0..=14.0).contains(&x) && (9.0..=23.0).contains(&y)
                || (18.0..=22.0).contains(&x) && (9.0..=23.0).contains(&y)
        }
        TrayState::Offline => {
            seg(x, y, (10.0, 10.0), (22.0, 22.0), 1.5) || seg(x, y, (22.0, 10.0), (10.0, 22.0), 1.5)
        }
    }
}

/// Colour at a point of the 32x32 box, or `None` when transparent. `Ok` is the bare logo; other
/// states put a coloured badge with their glyph over its corner, cut out of the logo by a ring.
fn paint(s: TrayState, x: f32, y: f32) -> Option<[f32; 3]> {
    if s != TrayState::Ok {
        let (bx, by, br) = BADGE;
        let d = (x - bx).hypot(y - by);
        if d <= br {
            // Map the badge onto the 32x32 glyph box (disc of radius 15 around 16,16).
            let k = 15.0 / br;
            if glyph(s, 16.0 + (x - bx) * k, 16.0 + (y - by) * k) {
                return Some([255.0; 3]);
            }
            return Some(colour(s).map(f32::from));
        }
        if d <= br + 1.2 {
            return None;
        }
    }
    logo(x * 8.0, y * 8.0)
}

/// ARGB32 (network byte order) pixmap of `size` x `size`, 3x3 supersampled.
pub fn render(s: TrayState, size: u32) -> Icon {
    let scale = 32.0 / size as f32;
    let mut data = Vec::with_capacity((size * size * 4) as usize);
    for py in 0..size {
        for px in 0..size {
            let (mut n, mut sum) = (0u32, [0.0f32; 3]);
            for sy in 0..3 {
                for sx in 0..3 {
                    let x = (px as f32 + (sx as f32 + 0.5) / 3.0) * scale;
                    let y = (py as f32 + (sy as f32 + 0.5) / 3.0) * scale;
                    if let Some(c) = paint(s, x, y) {
                        n += 1;
                        (0..3).for_each(|i| sum[i] += c[i]);
                    }
                }
            }
            let a = (n * 255 / 9) as u8;
            let c = |i: usize| {
                if n == 0 {
                    0
                } else {
                    (sum[i] / n as f32).round() as u8
                }
            };
            data.extend_from_slice(&[a, c(0), c(1), c(2)]);
        }
    }
    Icon {
        width: size as i32,
        height: size as i32,
        data,
    }
}

/// Rendered once per state: the tray asks for the pixmaps on every property read.
fn icons(s: TrayState) -> Vec<Icon> {
    static CACHE: [OnceLock<Vec<Icon>>; 5] = [const { OnceLock::new() }; 5];
    CACHE[s as usize]
        .get_or_init(|| vec![render(s, 22), render(s, 32), render(s, 64)])
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [TrayState; 5] = [
        TrayState::Ok,
        TrayState::Syncing,
        TrayState::Attention,
        TrayState::Paused,
        TrayState::Offline,
    ];

    #[test]
    fn every_state_has_a_distinct_non_empty_icon() {
        let imgs: Vec<_> = ALL.iter().map(|s| render(*s, 32)).collect();
        for (i, a) in imgs.iter().enumerate() {
            assert_eq!(a.data.len(), 32 * 32 * 4);
            assert!(a.data.chunks(4).any(|p| p[0] == 255), "opaque pixels");
            assert_eq!(a.data[0], 0, "corner is transparent");
            for b in &imgs[i + 1..] {
                assert_ne!(a.data, b.data);
            }
        }
    }

    #[test]
    fn badge_glyph_is_drawn_in_white() {
        let white = |s| {
            render(s, 64)
                .data
                .chunks(4)
                .filter(|p| p[0] == 255 && p[1] == 255 && p[2] == 255 && p[3] == 255)
                .count()
        };
        assert_eq!(white(TrayState::Ok), 0);
        for s in &ALL[1..] {
            assert!(white(*s) > 20, "{s:?}: {}", white(*s));
        }
    }

    #[test]
    fn ok_is_the_logo() {
        let ok = render(TrayState::Ok, 32);
        let px = |x: usize, y: usize| &ok.data[(y * 32 + x) * 4..][..4];
        // Background green in the lower left, light trunk in the middle.
        let bg = px(4, 20);
        assert_eq!(bg[0], 255);
        assert!(bg[2] > bg[1] && bg[2] > bg[3], "{bg:?}");
        let trunk = px(16, 20);
        assert!(
            trunk[1] > 200 && trunk[2] > 200 && trunk[3] > 200,
            "{trunk:?}"
        );
    }

    #[test]
    fn pixmap_sizes() {
        let sizes: Vec<_> = icons(TrayState::Ok).iter().map(|i| i.width).collect();
        assert_eq!(sizes, [22, 32, 64]);
    }
}
