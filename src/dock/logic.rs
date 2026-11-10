//! Matching and DIP geometry.

use crate::status_options;
pub use status_options::{STATUS_ITEMS, StatusItem, StatusPlacement};

use crate::config::WindowListMode;
use crate::indexer::AppEntry;

/// The fastest pointer the edge hold follows, in physical pixels a second.
/// A faster step is a jump, not a glide: a pen or touch tap, Remote Desktop,
/// or an app moving the pointer.
const MAX_GLIDE_SPEED: f64 = 10_000.0;
/// An older sample is from before a pause, not from the same motion.
const MAX_SAMPLE_GAP: std::time::Duration = std::time::Duration::from_millis(250);
/// The fast poll's interval: samples closer together still allow this much travel.
const MIN_SAMPLE_GAP: std::time::Duration = std::time::Duration::from_millis(15);

/// Whether the pointer could have glided from `previous` to `current` in
/// `elapsed`, rather than jumped there.
pub fn glided(
    previous: windows::Win32::Foundation::POINT,
    current: windows::Win32::Foundation::POINT,
    elapsed: std::time::Duration,
) -> bool {
    if elapsed > MAX_SAMPLE_GAP {
        return false;
    }
    let distance = f64::from(current.x - previous.x).hypot(f64::from(current.y - previous.y));
    distance <= MAX_GLIDE_SPEED * elapsed.max(MIN_SAMPLE_GAP).as_secs_f64()
}

/// Hold one downward crossing of a shared monitor edge inside the dock's span.
/// All coordinates are physical pixels; right and bottom edges are exclusive.
/// This only decides geometry and never reads or changes the actual pointer.
pub fn bottom_edge_hold(
    monitors: &[windows::Win32::Foundation::RECT],
    previous: windows::Win32::Foundation::POINT,
    current: windows::Win32::Foundation::POINT,
    dock_span: std::ops::Range<i32>,
    already_held: bool,
) -> Option<windows::Win32::Foundation::POINT> {
    use windows::Win32::Foundation::POINT;
    if already_held || current.y <= previous.y || !dock_span.contains(&current.x) {
        return None;
    }
    let contains = |rect: &&windows::Win32::Foundation::RECT, point: POINT| {
        (rect.left..rect.right).contains(&point.x) && (rect.top..rect.bottom).contains(&point.y)
    };
    let upper = monitors.iter().find(|rect| contains(rect, previous))?;
    let lower = monitors.iter().find(|rect| contains(rect, current))?;
    if upper.bottom != lower.top || !(upper.left..upper.right).contains(&current.x) {
        return None;
    }
    // Interpolate the sampled motion: a diagonal must cross the shared edge
    // inside the dock too, rather than merely finish below its horizontal span.
    let fraction = (f64::from(upper.bottom) - f64::from(previous.y)) / (f64::from(current.y) - f64::from(previous.y));
    let crossing_x = f64::from(previous.x) + (f64::from(current.x) - f64::from(previous.x)) * fraction;
    let left = upper.left.max(lower.left).max(dock_span.start);
    let right = upper.right.min(lower.right).min(dock_span.end);
    (crossing_x >= f64::from(left) && crossing_x < f64::from(right)).then_some(POINT {
        x: current.x,
        y: upper.bottom - 1,
    })
}

/// Keep the consumed hold only in the two-pixel band on either side of the seam.
pub fn at_held_edge(
    monitor: windows::Win32::Foundation::RECT,
    cursor: windows::Win32::Foundation::POINT,
    dock_span: &std::ops::Range<i32>,
) -> bool {
    dock_span.contains(&cursor.x) && cursor.y >= monitor.bottom - 2 && cursor.y < monitor.bottom + 2
}

#[cfg(test)]
mod edge_tests {
    use super::{at_held_edge, bottom_edge_hold, glided};
    use std::time::Duration;
    use windows::Win32::Foundation::{POINT, RECT};

    const UPPER: RECT = RECT {
        left: 0,
        top: 0,
        right: 2560,
        bottom: 1440,
    };
    const LOWER: RECT = RECT {
        left: 390,
        top: 1440,
        right: 2310,
        bottom: 2520,
    };

    fn point(x: i32, y: i32) -> POINT {
        POINT { x, y }
    }

    #[test]
    fn stacked_crossing_holds_at_last_physical_row_at_any_sample_speed() {
        for previous_y in [0, 1300, 1437, 1438, 1439] {
            for current_y in [1440, 1441, 1500, 2519] {
                assert_eq!(
                    bottom_edge_hold(
                        &[UPPER, LOWER],
                        point(1280, previous_y),
                        point(1280, current_y),
                        960..1600,
                        false
                    ),
                    Some(point(1280, 1439))
                );
            }
        }
    }

    #[test]
    fn jumps_and_samples_from_before_a_pause_are_not_glides() {
        let ms = Duration::from_millis;
        // A fast glide, up to 4000 px/s in testing, over one or two polls.
        assert!(glided(point(1280, 1380), point(1280, 1500), ms(30)));
        assert!(glided(point(1280, 1420), point(1280, 1450), ms(15)));
        assert!(glided(point(1280, 1100), point(1280, 1500), ms(100)));
        // Timer polls can come early: the shortest gap still allows a fast step.
        assert!(glided(point(1280, 1400), point(1280, 1500), ms(5)));
        // A tap on the lower screen while the pointer was high on the upper one.
        assert!(!glided(point(1280, 600), point(1280, 2280), ms(15)));
        assert!(!glided(point(1280, 600), point(1280, 2280), ms(100)));
        assert!(!glided(point(1280, 1300), point(1280, 2280), ms(30)));
        // A sideways jump that also crosses.
        assert!(!glided(point(100, 1430), point(1280, 1450), ms(15)));
        // A sample from before an idle pause.
        assert!(!glided(point(1280, 1438), point(1280, 1442), ms(400)));
    }

    #[test]
    fn three_screens_hold_each_shared_edge_but_not_the_last() {
        let top = RECT {
            top: -1080,
            bottom: 0,
            ..UPPER
        };
        let monitors = [top, UPPER, LOWER];
        assert_eq!(
            bottom_edge_hold(&monitors, point(1280, -20), point(1280, 30), 960..1600, false),
            Some(point(1280, -1))
        );
        assert_eq!(
            bottom_edge_hold(&monitors, point(1280, 1400), point(1280, 1500), 960..1600, false),
            Some(point(1280, 1439))
        );
        assert_eq!(
            bottom_edge_hold(&monitors, point(1280, 2500), point(1280, 2520), 960..1600, false),
            None
        );
    }

    #[test]
    fn isolated_side_by_side_gaps_and_upward_motion_pass_freely() {
        let beside = RECT {
            left: 2560,
            right: 4480,
            top: 0,
            bottom: 1440,
        };
        let gap = RECT { top: 1441, ..LOWER };
        for monitors in [vec![UPPER], vec![UPPER, beside], vec![UPPER, gap]] {
            assert_eq!(
                bottom_edge_hold(&monitors, point(1280, 1400), point(1280, 1500), 960..1600, false),
                None
            );
        }
        assert_eq!(
            bottom_edge_hold(
                &[UPPER, beside],
                point(2550, 1430),
                point(2570, 1435),
                2400..2600,
                false
            ),
            None
        );
        assert_eq!(
            bottom_edge_hold(&[UPPER, LOWER], point(1280, 1500), point(1280, 1400), 960..1600, false),
            None
        );
    }

    #[test]
    fn dock_span_and_actual_shared_width_are_half_open() {
        for (x, expected) in [
            (959, None),
            (960, Some(point(960, 1439))),
            (1599, Some(point(1599, 1439))),
            (1600, None),
            (200, None),
            (2400, None),
        ] {
            assert_eq!(
                bottom_edge_hold(&[UPPER, LOWER], point(x, 1400), point(x, 1500), 960..1600, false),
                expected
            );
        }
        // Both samples can be on screens while the diagonal crosses outside
        // their shared horizontal edge or outside the dock.
        assert_eq!(
            bottom_edge_hold(&[UPPER, LOWER], point(0, 1439), point(1280, 1500), 960..1600, false),
            None
        );
        let offset = RECT {
            left: 2000,
            right: 3920,
            ..LOWER
        };
        assert_eq!(
            bottom_edge_hold(
                &[UPPER, offset],
                point(2200, 1400),
                point(2700, 1500),
                2000..2800,
                false
            ),
            None
        );
    }

    #[test]
    fn second_push_is_free_and_leaving_then_reapproaching_can_hold_again() {
        let monitors = [UPPER, LOWER];
        let held = bottom_edge_hold(&monitors, point(1280, 1400), point(1280, 1500), 960..1600, false).unwrap();
        assert_eq!(
            bottom_edge_hold(&monitors, held, point(1280, 1500), 960..1600, true),
            None
        );
        assert_eq!(
            bottom_edge_hold(&monitors, point(1280, 1400), point(1280, 1500), 960..1600, false),
            Some(held)
        );
    }

    #[test]
    fn consumed_hold_resets_after_leaving_either_side_or_the_dock_span() {
        for y in [1438, 1439, 1440, 1441] {
            assert!(at_held_edge(UPPER, point(1280, y), &(960..1600)));
        }
        for (x, y) in [(1280, 1437), (1280, 1442), (959, 1439), (1600, 1439)] {
            assert!(!at_held_edge(UPPER, point(x, y), &(960..1600)));
        }
    }

    #[test]
    fn mixed_dpi_uses_physical_span_without_rescaling_monitor_coordinates() {
        // Upper is 2560x1440 at 125%; lower is 1920x1080 at 100%, offset 390.
        // A 512 DIP dock on the upper monitor is 640 physical pixels wide.
        assert_eq!(
            bottom_edge_hold(&[UPPER, LOWER], point(1599, 1420), point(1599, 1460), 960..1600, false),
            Some(point(1599, 1439))
        );
        let upper_left = RECT {
            left: -2560,
            right: 0,
            top: -1440,
            bottom: 0,
        };
        let lower_left = RECT {
            left: -2170,
            right: -250,
            top: 0,
            bottom: 1080,
        };
        assert_eq!(
            bottom_edge_hold(
                &[upper_left, lower_left],
                point(-1280, -40),
                point(-1280, 40),
                -1600..-960,
                false
            ),
            Some(point(-1280, -1))
        );
    }
}

pub const DEFAULT_APP_ICON_SIZE: f32 = 32.0;
pub const MIN_APP_ICON_SIZE: f32 = 24.0;
pub const MAX_APP_ICON_SIZE: f32 = 40.0;
pub const TILE_TOP: f32 = 5.0;
pub const TILE_BOTTOM: f32 = 51.0;
pub const TILE_RADIUS: f32 = 8.0;
pub const ICON_CENTER_Y: f32 = 26.0;
pub const INDICATOR_TOP: f32 = 46.0;

pub fn slide_value(from: f32, to: f32, progress: f32) -> f32 {
    let t = progress.clamp(0.0, 1.0);
    if t == 0.0 {
        return from;
    }
    if t == 1.0 {
        return to;
    }
    let ease = if to < from {
        // A restrained ease-out-back makes the dock settle just past its
        // visible position. Hiding remains a monotone smoothstep.
        const OVERSHOOT: f32 = 1.1;
        let remaining = t - 1.0;
        1.0 + (OVERSHOOT + 1.0) * remaining.powi(3) + OVERSHOOT * remaining.powi(2)
    } else {
        crate::ease::smoothstep(t)
    };
    from + (to - from) * ease
}

pub fn icon_pixels(dpi: u32, size: f32) -> i32 {
    (size * dpi as f32 / 96.0).round() as i32
}

pub const HEIGHT: f32 = 56.0;
pub const MARGIN: f32 = 9.0;
/// The largest gap below the dock `dock_margin` allows, in DIPs.
pub const MAX_MARGIN: f32 = 24.0;
pub const SLOT: f32 = 48.0;
pub const OWN_ICON_W: f32 = 32.0;
pub const OWN_INNER_GAP: f32 = 4.0;

/// Reserve the widest percentage at every value, including missing hardware.
/// Stable 0.6.1 used 46 DIPs for sound and 50 for battery.
pub fn own_icon_width(item: StatusItem, percent_width: f32) -> f32 {
    match item {
        StatusItem::Sound => (17.0f32.max(percent_width) + 4.0).min(46.0),
        StatusItem::Battery => (17.0f32.max(percent_width) + 4.0).min(50.0),
        _ => OWN_ICON_W,
    }
}

/// Only sound's current placement owns volume wheel input.
pub fn wheel_changes_volume(part: Option<Part>, placement: StatusPlacement) -> bool {
    match part {
        Some(Part::Status) => placement.group[StatusItem::Sound as usize],
        Some(Part::Icon(StatusItem::Sound)) => placement.icons[StatusItem::Sound as usize],
        _ => false,
    }
}

pub const PAD: f32 = 8.0;
pub const SEPARATOR: f32 = 9.0;

pub fn layout_scale(app_icon_size: f32) -> f32 {
    app_icon_size / DEFAULT_APP_ICON_SIZE
}

pub fn height(scale: f32) -> f32 {
    HEIGHT * scale
}
/// The gap below the dock, from `dock_margin` in DIPs at the default icon size.
pub fn margin(margin: f32, scale: f32) -> f32 {
    margin.clamp(0.0, MAX_MARGIN) * scale
}
pub fn slot(scale: f32) -> f32 {
    SLOT * scale
}
pub fn pad(scale: f32) -> f32 {
    PAD * scale
}
pub fn separator_width(scale: f32) -> f32 {
    SEPARATOR * scale
}

pub fn left(index: usize) -> f32 {
    PAD + index as f32 * SLOT
}

pub fn left_scaled(index: usize, scale: f32) -> f32 {
    left(index) * scale
}

pub fn hit(x: f32, y: f32, running: usize) -> Option<usize> {
    if !(0.0..HEIGHT).contains(&y) {
        return None;
    }
    (0..1 + running).find(|&i| (left(i)..left(i) + SLOT).contains(&x))
}

pub fn hit_scaled(x: f32, y: f32, running: usize, scale: f32) -> Option<usize> {
    hit(x / scale, y / scale, running)
}

/// App slots and the optional rule between visible pinned and running apps.
#[derive(Clone, Copy)]
pub struct AppLayout {
    pub count: usize,
    pub pinned: usize,
}

impl AppLayout {
    pub fn divider(self) -> bool {
        self.pinned > 0 && self.pinned < self.count
    }
    pub fn gap(self) -> f32 {
        if self.divider() { SEPARATOR } else { 0.0 }
    }
    pub fn left(self, index: usize, scale: f32) -> f32 {
        (left(index)
            + if self.divider() && index > self.pinned {
                SEPARATOR
            } else {
                0.0
            })
            * scale
    }
    pub fn hit(self, x: f32, y: f32, scale: f32) -> Option<usize> {
        if !self.divider() {
            return hit_scaled(x, y, self.count, scale);
        }
        if !(0.0..height(scale)).contains(&y) {
            return None;
        }
        (0..=self.count).find(|&i| (self.left(i, scale)..self.left(i, scale) + slot(scale)).contains(&x))
    }
    /// Clamps a drag to an app slot, including the divider and outside edges.
    pub fn slot_at(self, x: f32, scale: f32) -> Option<usize> {
        if self.count == 0 {
            return None;
        }
        let x = x.clamp(self.left(1, scale), self.left(self.count, scale) + slot(scale) - 0.01);
        self.hit(x, 0.0, scale).or(Some(
            if x < self.left(self.pinned + 1, scale) - separator_width(scale) / 2.0 {
                self.pinned
            } else {
                self.pinned + 1
            },
        ))
    }

    /// The divider's midpoint separates groups. Empty groups have an edge target.
    pub fn drop_target(self, x: f32, scale: f32, scroll: usize, pins: usize) -> Option<DropTarget> {
        let mut index = self.slot_at(x, scale)? - 1 + scroll;
        let boundary = if pins == 0 {
            self.left(1, scale) + slot(scale) / 2.0
        } else if pins < scroll {
            f32::NEG_INFINITY
        } else if pins >= scroll + self.count {
            self.left(pins - scroll, scale) + slot(scale)
        } else {
            self.left(pins - scroll + 1, scale) - self.gap() * scale / 2.0
        };
        let pinned = x < boundary;
        // The pin side of the gap appends to the pins instead of replacing the last pin's slot.
        if pinned && self.divider() && x >= self.left(self.pinned, scale) + slot(scale) {
            index = pins;
        }
        Some(DropTarget { index, pinned })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct DropTarget {
    pub index: usize,
    pub pinned: bool,
}

/// Moves an app and returns the new pin count, keeping both groups contiguous.
pub fn move_app<T>(items: &mut Vec<T>, from: usize, target: DropTarget, pins: usize) -> usize {
    if from >= items.len() || target.index >= items.len() {
        return pins;
    }
    let remaining_pins = pins - usize::from(from < pins);
    let to = if target.pinned {
        target.index.min(remaining_pins)
    } else {
        target.index.max(remaining_pins)
    };
    move_item(items, from, to);
    remaining_pins + usize::from(target.pinned)
}

/// Moves an item, shifting the ones between.
pub fn move_item<T>(items: &mut Vec<T>, from: usize, to: usize) {
    if from != to && from < items.len() && to < items.len() {
        let item = items.remove(from);
        items.insert(to, item);
    }
}

/// Blocks in the dock's saved row order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Launcher,
    Apps,
    Tray,
    Status,
    Icon(StatusItem),
    Clock,
}

pub const DEFAULT_ORDER: [Section; 9] = [
    Section::Launcher,
    Section::Apps,
    Section::Tray,
    Section::Status,
    Section::Icon(StatusItem::Sound),
    Section::Icon(StatusItem::Battery),
    Section::Icon(StatusItem::Wifi),
    Section::Icon(StatusItem::Bluetooth),
    Section::Clock,
];

impl Section {
    pub fn name(self) -> &'static str {
        match self {
            Self::Launcher => "launcher",
            Self::Apps => "apps",
            Self::Tray => "tray",
            Self::Status => "status",
            Self::Icon(item) => item.name(),
            Self::Clock => "clock",
        }
    }
}

/// Unknown and duplicate names disappear. An omitted block goes after the block
/// it follows by default, so a section added in a later version starts in its usual place.
pub fn section_order<'a>(names: impl IntoIterator<Item = &'a str>) -> [Section; 9] {
    let mut order = Vec::with_capacity(9);
    for section in names
        .into_iter()
        .filter_map(|name| DEFAULT_ORDER.into_iter().find(|section| section.name() == name))
    {
        if !order.contains(&section) {
            order.push(section);
        }
    }
    for (i, section) in DEFAULT_ORDER.into_iter().enumerate() {
        if !order.contains(&section) {
            let at = match i {
                0 => 0,
                _ => order.iter().position(|&item| item == DEFAULT_ORDER[i - 1]).unwrap() + 1,
            };
            order.insert(at, section);
        }
    }
    order.try_into().unwrap()
}

pub fn move_section(order: &mut [Section; 9], section: Section, target: Section) {
    let from = order.iter().position(|&item| item == section).unwrap();
    let to = order.iter().position(|&item| item == target).unwrap();
    if from < to {
        order[from..=to].rotate_left(1);
    } else {
        order[to..=from].rotate_right(1);
    }
}

/// One padded row, with section gaps only outside adjacent own-icon clusters.
#[derive(Clone, Copy)]
pub struct RowLayout {
    /// The search button in slot 0. Without it the apps start at slot 1 and nothing is hit at 0.
    pub launcher: bool,
    pub apps: AppLayout,
    pub order: [Section; 9],
    pub tray: Option<TrayLayout>,
    pub status: StatusPlacement,
    pub percent_width: f32,
}

impl RowLayout {
    pub fn sections(self, scale: f32) -> impl Iterator<Item = (Section, f32, f32)> {
        let mut x = pad(scale);
        let mut previous = None;
        self.order.into_iter().filter_map(move |section| {
            let width = match section {
                Section::Launcher if self.launcher => SLOT,
                Section::Launcher => 0.0,
                Section::Apps => self.apps.count as f32 * SLOT + self.apps.gap(),
                Section::Tray => self.tray.map_or(0.0, |tray| {
                    tray.chevron_width() + tray.inline.min(MAX_INLINE) as f32 * TRAY_W
                }),
                Section::Status => {
                    if self.status.group.contains(&true) {
                        STATUS_W
                    } else {
                        0.0
                    }
                }
                Section::Icon(item) => {
                    if self.status.icons[item as usize] {
                        own_icon_width(item, self.percent_width)
                    } else {
                        0.0
                    }
                }
                Section::Clock => CLOCK_W,
            } * scale;
            if width == 0.0 {
                return None;
            }
            if previous.is_some() {
                x += if matches!((previous, section), (Some(Section::Icon(_)), Section::Icon(_))) {
                    OWN_INNER_GAP * scale
                } else {
                    separator_width(scale)
                };
            }
            previous = Some(section);
            let left = x;
            x += width;
            Some((section, left, width))
        })
    }

    pub fn section_left(self, section: Section, scale: f32) -> Option<f32> {
        self.sections(scale)
            .find(|&(item, _, _)| item == section)
            .map(|(_, left, _)| left)
    }

    pub fn width(self, scale: f32) -> f32 {
        self.sections(scale)
            .last()
            .map_or(2.0 * pad(scale), |(_, left, width)| left + width + pad(scale))
    }

    pub fn left(self, index: usize, scale: f32) -> f32 {
        if index == 0 {
            return self.section_left(Section::Launcher, scale).unwrap_or(pad(scale));
        }
        self.section_left(Section::Apps, scale).unwrap_or(pad(scale)) + self.apps.left(index, scale)
            - left_scaled(1, scale)
    }

    pub fn hit(self, x: f32, y: f32, scale: f32) -> Option<usize> {
        if !(0.0..height(scale)).contains(&y) {
            return None;
        }
        (usize::from(!self.launcher)..=self.apps.count)
            .find(|&index| (self.left(index, scale)..self.left(index, scale) + slot(scale)).contains(&x))
    }

    pub fn part_left(self, part: Part, scale: f32) -> Option<f32> {
        let (section, offset) = match part {
            Part::Chevron if self.tray.is_some_and(|tray| tray.overflow) => (Section::Tray, 0.0),
            Part::Chevron => return None,
            Part::Tray(index) if self.tray.is_some_and(|tray| index < tray.inline.min(MAX_INLINE)) => (
                Section::Tray,
                self.tray.unwrap().chevron_width() + index as f32 * TRAY_W,
            ),
            Part::Tray(_) => return None,
            Part::Status => (Section::Status, 0.0),
            Part::Icon(item) => (Section::Icon(item), 0.0),
            Part::Clock => (Section::Clock, 0.0),
        };
        self.section_left(section, scale).map(|left| left + offset * scale)
    }

    pub fn part_width(self, part: Part, scale: f32) -> f32 {
        match part {
            Part::Icon(item) => own_icon_width(item, self.percent_width) * scale,
            _ => part.width_scaled(scale),
        }
    }

    pub fn part_hit(self, x: f32, y: f32, parts: &[Part], scale: f32) -> Option<Part> {
        if !(0.0..height(scale)).contains(&y) {
            return None;
        }
        parts.iter().copied().find(|part| {
            self.part_left(*part, scale)
                .is_some_and(|left| (left..left + self.part_width(*part, scale)).contains(&x))
        })
    }

    /// Gaps belong to their nearest block; no target splits the apps or tray.
    pub fn section_at(self, x: f32, scale: f32) -> Section {
        // At a shared icon edge, agree with part_hit's half-open slots.
        if let Some((section, _, _)) = self
            .sections(scale)
            .find(|&(_, left, width)| (left..left + width).contains(&x))
        {
            return section;
        }
        self.sections(scale)
            .min_by(|(_, a, aw), (_, b, bw)| {
                let distance = |left: f32, width: f32| (left - x).max(0.0).max(x - left - width);
                distance(*a, *aw).total_cmp(&distance(*b, *bw))
            })
            .unwrap()
            .0
    }

    /// Cross a neighboring block's center before shifting it past the dragged block.
    pub fn section_target(self, section: Section, x: f32, scale: f32) -> Section {
        let from = self.order.iter().position(|&item| item == section).unwrap();
        let mut target = section;
        for (item, left, width) in self.sections(scale) {
            let at = self.order.iter().position(|&entry| entry == item).unwrap();
            let center = left + width / 2.0;
            if (at < from && x < center && target == section) || (at > from && x >= center) {
                target = item;
            }
        }
        target
    }

    pub fn drop_target(self, x: f32, scale: f32, scroll: usize, pins: usize) -> Option<DropTarget> {
        let local = x - self.section_left(Section::Apps, scale)? + left_scaled(1, scale);
        self.apps.drop_target(local, scale, scroll, pins)
    }
}

/// Pins keep their saved order; running apps keep their first-seen order.
pub fn pinned_first<T>(
    pins: impl IntoIterator<Item = T>,
    mut running: Vec<T>,
    same: impl Fn(&T, &T) -> bool,
) -> Vec<T> {
    let mut ordered = Vec::new();
    for pin in pins {
        if let Some(at) = running.iter().position(|item| same(&pin, item)) {
            ordered.push(running.remove(at));
        } else {
            ordered.push(pin);
        }
    }
    ordered.extend(running);
    ordered
}

pub const CHEVRON_W: f32 = 28.0;
pub const TRAY_W: f32 = 32.0;
pub const STATUS_W: f32 = SLOT;
pub const STATUS_CELL: f32 = 20.0;

/// Top-left of a matrix cell, relative to its slot, in DIPs.
pub fn status_cell(index: usize) -> (f32, f32) {
    (
        4.0 + (index % 2) as f32 * STATUS_CELL,
        8.0 + (index / 2) as f32 * STATUS_CELL,
    )
}
/// Visible matrix cells in home order.
pub fn status_cells(group: [bool; 4]) -> Vec<(StatusItem, f32, f32, f32)> {
    let count = group.iter().filter(|&&shown| shown).count();
    let mut cells = Vec::new();
    for (i, item) in STATUS_ITEMS.into_iter().enumerate() {
        if !group[i] {
            continue;
        }
        let (x, y, size) = match count {
            1 => (10.0, 14.0, 28.0),
            2 => (4.0 + cells.len() as f32 * STATUS_CELL, 18.0, STATUS_CELL),
            _ => {
                let (x, y) = status_cell(i);
                (x, y, STATUS_CELL)
            }
        };
        cells.push((item, x, y, size));
    }
    cells
}
pub const CLOCK_W: f32 = 88.0;
/// The window list above an app icon: its padding, one row per window, and
/// the widest a row may be before it is clipped, in DIPs.
pub const LIST_PAD: (f32, f32) = (7.0, 3.0);
pub const LIST_ROW: f32 = 22.0;
pub const LIST_TEXT_MAX: f32 = 280.0;
/// Text-list row highlight radius, in DIPs.
pub const LIST_RADIUS: f32 = 5.0;
/// Live window previews, in DIPs: previews sit side by side with titles above.
pub const THUMB_MIN_W: f32 = 144.0;
pub const THUMB_MAX_W: f32 = 260.0;
pub const THUMB_INSET: f32 = 6.0;
pub const THUMB_H: f32 = 112.5;
pub const THUMB_TITLE_H: f32 = 28.0;
pub const THUMB_TILE_H: f32 = THUMB_H + THUMB_TITLE_H + THUMB_INSET;
/// The overflow tile is text only, so it need not be as wide as a preview.
pub const THUMB_MORE_W: f32 = 76.0;
pub const THUMB_PAD: f32 = 6.0;
/// Title chrome and fallback icon metrics, in DIPs.
pub const THUMB_TEXT_OFFSET: f32 = 28.0;
pub const THUMB_ICON: f32 = 16.0;
pub const THUMB_FALLBACK_ICON: f32 = 48.0;
pub const THUMB_DEFAULT_W: f32 = 200.0;
pub const THUMB_CLOSE_GLYPH: f32 = 3.0;
pub const THUMB_CLOSE_INSET: f32 = 3.0;
pub const THUMB_MORE_TEXT_INSET: f32 = 10.0;
pub const THUMB_MUTED_ALPHA: f32 = 0.75;
pub const THUMB_ACTIVE_ALPHA: f32 = 0.5;

/// Snaps all edges to physical pixels, returning DIPs for Direct2D and hits.
pub fn thumbnail_snap(edges: [f32; 4], scale: f32) -> [f32; 4] {
    edges.map(|edge| (edge * scale).round() / scale)
}

/// Tile bounds, including the overflow tile when column equals widths.len().
pub fn thumbnail_rect(widths: &[f32], column: usize, scale: f32) -> [f32; 4] {
    let left = thumbnail_left(widths, column);
    let width = widths.get(column).copied().unwrap_or(THUMB_MORE_W);
    thumbnail_snap([left, THUMB_PAD, left + width, THUMB_PAD + THUMB_TILE_H], scale)
}

/// Image area shares the tile's snapped edges with rendering and DWM placement.
pub fn thumbnail_preview_rect(widths: &[f32], column: usize, scale: f32) -> [f32; 4] {
    let [left, top, right, bottom] = thumbnail_rect(widths, column, scale);
    thumbnail_snap(
        [
            left + THUMB_INSET,
            top + THUMB_TITLE_H,
            right - THUMB_INSET,
            bottom - THUMB_INSET,
        ],
        scale,
    )
}

/// Close target occupies the title's trailing square.
pub fn thumbnail_close_rect(widths: &[f32], column: usize, scale: f32) -> [f32; 4] {
    let [_, top, right, _] = thumbnail_rect(widths, column, scale);
    thumbnail_snap([right - THUMB_TITLE_H, top, right, top + THUMB_TITLE_H], scale)
}

/// Physical width of the variable-width tiles and optional overflow tile.
pub fn thumbnail_width(widths: &[f32], more: bool, scale: f32) -> i32 {
    let dip = widths.iter().sum::<f32>()
        + if more { THUMB_MORE_W } else { 0.0 }
        + (widths.len() + usize::from(more) + 1) as f32 * THUMB_PAD;
    (dip * scale).ceil() as i32
}

/// Fits a source inside a preview without stretching; zero dimensions have no image.
pub fn preview_fit(sw: usize, sh: usize, dw: usize, dh: usize) -> (usize, usize) {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return (0, 0);
    }
    let ratio = (dw as f64 / sw as f64).min(dh as f64 / sh as f64);
    (
        ((sw as f64 * ratio).round() as usize).clamp(1, dw),
        ((sh as f64 * ratio).round() as usize).clamp(1, dh),
    )
}

/// Left edge of a tile in popup DIPs, shared by rendering and hit testing.
pub fn thumbnail_left(widths: &[f32], column: usize) -> f32 {
    THUMB_PAD + widths.iter().take(column).sum::<f32>() + column as f32 * THUMB_PAD
}

/// Aspect-derived tile width, bounded for narrow and wide sources.
pub fn thumbnail_tile_width(w: usize, h: usize) -> f32 {
    if w == 0 || h == 0 {
        return THUMB_DEFAULT_W;
    }
    (THUMB_H * w as f32 / h as f32 + 2.0 * THUMB_INSET).clamp(THUMB_MIN_W, THUMB_MAX_W)
}

/// Hit testing excludes padding, gaps and the overflow tile.
pub fn thumbnail_hit(x: f32, y: f32, widths: &[f32], scale: f32) -> Option<usize> {
    (0..widths.len()).find(|&column| {
        let [left, top, right, bottom] = thumbnail_rect(widths, column, scale);
        (left..right).contains(&x) && (top..bottom).contains(&y)
    })
}

/// Only actual window tiles have a close target; overflow is never actionable.
pub fn thumbnail_close_hit(x: f32, y: f32, widths: &[f32], column: usize, scale: f32) -> bool {
    if column >= widths.len() {
        return false;
    }
    let [left, top, right, bottom] = thumbnail_close_rect(widths, column, scale);
    (left..right).contains(&x) && (top..bottom).contains(&y)
}

/// Physical-pixel height of a preview popup: one tile plus both paddings.
pub fn thumbnail_height(scale: f32) -> i32 {
    ((THUMB_TILE_H + 2.0 * THUMB_PAD) * scale).ceil() as i32
}

/// How many preview tiles fit in a physical-pixel width, including paddings.
pub fn thumbnail_columns(available: i32, scale: f32, widths: &[f32]) -> usize {
    if thumbnail_width(widths, false, scale) <= available {
        return widths.len();
    }
    (0..widths.len())
        .rev()
        .find(|&n| thumbnail_width(&widths[..n], true, scale) <= available)
        .unwrap_or(0)
}

/// Whole rows that fit in a physical-pixel height, including both DIP paddings.
/// The popup rounds to whole physical pixels at fractional scales.
fn list_rows(available: i32, scale: f32, padding: f32, row: f32) -> usize {
    let available = available.max(0) as f32;
    let rows = ((available / scale - 2.0 * padding).max(0.0) / row).floor() as usize;
    if rows > 0 && ((rows as f32 * row + 2.0 * padding) * scale).ceil() > available {
        rows - 1
    } else {
        rows
    }
}

/// Whole rows of window titles that fit in a physical-pixel height.
pub fn window_list_rows(available: i32, scale: f32, padding: f32) -> usize {
    list_rows(available, scale, padding, LIST_ROW)
}

pub fn show_window_list(mode: WindowListMode, windows: usize) -> bool {
    windows > 0
        && (mode == WindowListMode::Always
            || mode == WindowListMode::Multiple && windows > 1
            || mode == WindowListMode::Thumbnails)
}
/// Notification-area icons shown in the dock; the rest are behind the chevron.
pub const MAX_INLINE: usize = 5;
/// Tray icons share the dock's enlarged visual rhythm.
pub const TRAY_ICON: f32 = 18.0;

/// The status parts after the apps, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// Opens the notification-area flyout.
    Chevron,
    /// The nth notification-area icon shown in the dock.
    Tray(usize),
    Status,
    Icon(StatusItem),
    Clock,
}

impl Part {
    pub fn width(self) -> f32 {
        match self {
            Part::Chevron => CHEVRON_W,
            Part::Tray(_) => TRAY_W,
            Part::Status => STATUS_W,
            Part::Icon(_) => OWN_ICON_W,
            Part::Clock => CLOCK_W,
        }
    }

    pub fn width_scaled(self, scale: f32) -> f32 {
        self.width() * scale
    }
}

/// Notification icons in the dock and whether any remain in the flyout.
#[derive(Clone, Copy)]
pub struct TrayLayout {
    pub inline: usize,
    pub overflow: bool,
}

impl TrayLayout {
    fn chevron_width(self) -> f32 {
        if self.overflow { CHEVRON_W } else { 0.0 }
    }
}

/// The tray, fixed status matrix and clock, in order.
pub fn parts(tray: Option<TrayLayout>) -> Vec<Part> {
    let tray = tray.map(|tray| {
        tray.overflow
            .then_some(Part::Chevron)
            .into_iter()
            .chain((0..tray.inline.min(MAX_INLINE)).map(Part::Tray))
    });
    tray.into_iter().flatten().chain([Part::Status, Part::Clock]).collect()
}

/// The notification-area flyout: a grid of cells, as in Windows 11.
pub const FLYOUT_CELL: f32 = 40.0;
pub const FLYOUT_PAD: f32 = 8.0;
pub const FLYOUT_COLUMNS: usize = 5;
/// Space between the flyout and the dock.
pub const FLYOUT_GAP: f32 = 8.0;

/// The flyout's size in DIPs for `count` icons; no icons need no space.
pub fn flyout_size(count: usize) -> (f32, f32) {
    if count == 0 {
        return (0.0, 0.0);
    }
    let columns = count.min(FLYOUT_COLUMNS);
    let rows = count.div_ceil(FLYOUT_COLUMNS);
    (
        2.0 * FLYOUT_PAD + columns as f32 * FLYOUT_CELL,
        2.0 * FLYOUT_PAD + rows as f32 * FLYOUT_CELL,
    )
}

/// The cell's top-left corner.
pub fn flyout_cell(index: usize) -> (f32, f32) {
    (
        FLYOUT_PAD + (index % FLYOUT_COLUMNS) as f32 * FLYOUT_CELL,
        FLYOUT_PAD + (index / FLYOUT_COLUMNS) as f32 * FLYOUT_CELL,
    )
}

pub fn flyout_hit(x: f32, y: f32, count: usize) -> Option<usize> {
    if x < FLYOUT_PAD || y < FLYOUT_PAD {
        return None;
    }
    let column = ((x - FLYOUT_PAD) / FLYOUT_CELL) as usize;
    let index = ((y - FLYOUT_PAD) / FLYOUT_CELL) as usize * FLYOUT_COLUMNS + column;
    (column < FLYOUT_COLUMNS && index < count).then_some(index)
}

/// Wheel delta per volume percent, for 2% per 120-delta notch.
pub const WHEEL_PER_PERCENT: i32 = 60;

/// Spends whole percents of the accumulated wheel `delta` on `percent`, and
/// returns the new volume with the leftover delta, for precision touchpads.
pub fn wheel_volume(percent: u32, delta: i32) -> (u32, i32) {
    let steps = delta / WHEEL_PER_PERCENT;
    ((percent as i32 + steps).clamp(0, 100) as u32, delta % WHEEL_PER_PERCENT)
}

/// Wheel travel that switches one desktop: a mouse wheel's notch.
pub const DESKTOP_NOTCH: i32 = 120;

/// Adds wheel `delta` to the `travel` so far, negative toward the right.
/// Returns whether to switch right or left once a notch is complete, and the
/// travel left over. Turning the wheel back starts over.
pub fn wheel_desktop(travel: i32, delta: i32) -> (Option<bool>, i32) {
    let travel = if travel != 0 && (travel < 0) != (delta < 0) {
        delta
    } else {
        travel + delta
    };
    if travel.abs() >= DESKTOP_NOTCH {
        (Some(travel < 0), 0)
    } else {
        (None, travel)
    }
}

fn normalize(path: &str) -> String {
    path.trim()
        .trim_matches('"')
        .replace('/', "\\")
        .trim_start_matches(r"\\?\")
        .to_lowercase()
}

/// Paths must match completely: unrelated programs often share a filename.
pub fn match_app<'a>(apps: &'a [AppEntry], exe: &str, aumid: Option<&str>) -> Option<&'a AppEntry> {
    if let Some(id) = aumid.filter(|s| !s.is_empty())
        && let Some(app) = apps.iter().find(|app| app.id.eq_ignore_ascii_case(id))
    {
        return Some(app);
    }
    if exe.is_empty()
        || exe
            .rsplit(['\\', '/'])
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("ApplicationFrameHost.exe"))
    {
        return None;
    }
    // An ID names the exact app, so a window that has one is never guessed at.
    let family = package_family(exe).filter(|_| aumid.is_none_or(str::is_empty));
    let exe = normalize(exe);
    apps.iter()
        .find(|app| app.path.as_deref().is_some_and(|path| normalize(path) == exe) || normalize(&app.id) == exe)
        // A Store app's exe cannot be started by path, so without an ID fall
        // back to its package's app.
        .or_else(|| package_app(apps, &family?))
}

/// The app of a Store package, from the package's family name, if `apps`
/// holds exactly one. A package with several apps does not say which of them
/// a file in its folder belongs to.
pub fn package_app<'a>(apps: &'a [AppEntry], family: &str) -> Option<&'a AppEntry> {
    let prefix = format!("{}!", family.to_ascii_lowercase());
    let mut found = apps
        .iter()
        .filter(|app| app.id.to_ascii_lowercase().starts_with(&prefix));
    let app = found.next()?;
    found.next().is_none().then_some(app)
}

/// Points pins at a Store app's ID where they still hold a path into its
/// package folder, which Windows refuses to start. Such pins were made before
/// the dock matched Store apps to their IDs. Returns whether a pin changed.
pub fn migrate_packaged_pins(pins: &mut Vec<AppEntry>, apps: &[AppEntry]) -> bool {
    let mut changed = false;
    for pin in pins.iter_mut() {
        if pin.id.contains('!') {
            continue;
        }
        let folder = pin.path.as_deref().unwrap_or(&pin.id);
        let Some(app) = package_family(folder).and_then(|family| package_app(apps, &family)) else {
            continue;
        };
        *pin = app.clone();
        changed = true;
    }
    if changed {
        // Two old pins of one app are now the same pin.
        let mut seen: Vec<String> = Vec::new();
        pins.retain(|pin| {
            let id = pin.id.to_ascii_lowercase();
            !seen.contains(&id) && {
                seen.push(id);
                true
            }
        });
    }
    changed
}

/// A Store app's package family name from its install folder:
/// `…\WindowsApps\Microsoft.WindowsTerminal_1.24.12741.0_x64__8wekyb3d8bbwe\WindowsTerminal.exe`
/// gives `Microsoft.WindowsTerminal_8wekyb3d8bbwe`.
pub fn package_family(exe: &str) -> Option<String> {
    const APPS: &str = r"\windowsapps\";
    let at = exe.to_ascii_lowercase().find(APPS)? + APPS.len();
    let folder = exe.get(at..)?.split('\\').next()?;
    let (full, publisher) = folder.split_once("__")?;
    let name = full.split('_').next()?;
    (!name.is_empty() && !publisher.is_empty()).then(|| format!("{name}_{publisher}"))
}

/// Keeps items in the order they first appeared. The window list arrives in
/// z-order, which changes whenever an app is focused; following it directly
/// made a clicked icon jump to another place in the dock.
pub fn stable_order<T>(previous: Vec<T>, current: Vec<T>, same: impl Fn(&T, &T) -> bool) -> Vec<T> {
    let mut current = current;
    let mut ordered = Vec::with_capacity(current.len());
    for old in previous {
        if let Some(at) = current.iter().position(|new| same(&old, new)) {
            ordered.push(current.remove(at));
        }
    }
    ordered.append(&mut current);
    ordered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_fixed_widths_drive_all_pointer_geometry() {
        let row = RowLayout {
            launcher: true,
            apps: AppLayout { count: 1, pinned: 0 },
            order: DEFAULT_ORDER,
            tray: None,
            status: StatusPlacement {
                group: [false; 4],
                icons: [true; 4],
            },
            percent_width: 34.0,
        };
        for scale in [0.75, 1.0, 1.25, 2.0] {
            let mut end = None;
            for item in STATUS_ITEMS {
                let part = Part::Icon(item);
                let left = row.part_left(part, scale).unwrap();
                let width = own_icon_width(item, row.percent_width) * scale;
                assert_eq!(row.part_width(part, scale), width);
                if let Some(previous) = end {
                    assert_eq!(left, previous + OWN_INNER_GAP * scale);
                    assert_eq!(row.part_hit(left - scale, 28.0 * scale, &[part], scale), None);
                }
                assert_eq!(
                    row.part_hit(left + width - 0.1, 28.0 * scale, &[part], scale),
                    Some(part)
                );
                assert_eq!(row.part_hit(left + width, 28.0 * scale, &[part], scale), None);
                assert_eq!(row.section_at(left + width - 0.1, scale), Section::Icon(item));
                assert_eq!(
                    row.section_target(Section::Apps, left + width / 2.0, scale),
                    Section::Icon(item)
                );
                end = Some(left + width);
            }
            let clock = row.part_left(Part::Clock, scale).unwrap();
            assert_eq!(clock, end.unwrap() + SEPARATOR * scale);
            assert_eq!(row.width(scale), clock + (CLOCK_W + PAD) * scale);
        }
        assert_eq!(own_icon_width(StatusItem::Sound, 0.0), 21.0);
        assert_eq!(own_icon_width(StatusItem::Sound, 34.0), 38.0);
        assert_eq!(own_icon_width(StatusItem::Battery, 34.0), 38.0);
        assert_eq!(own_icon_width(StatusItem::Sound, 80.0), 46.0);
        assert_eq!(own_icon_width(StatusItem::Battery, 80.0), 50.0);
        for measured in [0.0, 28.0, 80.0] {
            assert!(own_icon_width(StatusItem::Sound, measured) <= 46.0);
            assert!(own_icon_width(StatusItem::Battery, measured) <= 50.0);
            assert_eq!(own_icon_width(StatusItem::Wifi, measured), 32.0);
        }
    }

    #[test]
    fn wheel_volume_follows_sound_placement_only() {
        for (group, own) in [(true, false), (false, true), (false, false)] {
            let placement = StatusPlacement {
                group: [group, true, true, true],
                icons: [own, true, true, true],
            };
            assert_eq!(wheel_changes_volume(Some(Part::Status), placement), group);
            for item in STATUS_ITEMS {
                assert_eq!(
                    wheel_changes_volume(Some(Part::Icon(item)), placement),
                    item == StatusItem::Sound && own
                );
            }
            for part in [None, Some(Part::Clock), Some(Part::Chevron), Some(Part::Tray(0))] {
                assert!(!wheel_changes_volume(part, placement));
            }
        }
    }

    #[test]
    fn own_icons_cluster_in_visible_order_and_keep_individual_targets() {
        let row = RowLayout {
            launcher: true,
            percent_width: 28.0,
            apps: AppLayout { count: 0, pinned: 0 },
            order: DEFAULT_ORDER,
            tray: None,
            status: StatusPlacement {
                group: [true, false, false, false],
                icons: [false, false, true, true],
            },
        };
        for size in [24.0, 32.0, 40.0] {
            let scale = layout_scale(size);
            let sections: Vec<_> = row.sections(scale).collect();
            for pair in sections.windows(2) {
                let gap = if matches!((pair[0].0, pair[1].0), (Section::Icon(_), Section::Icon(_))) {
                    OWN_INNER_GAP
                } else {
                    SEPARATOR
                };
                assert_eq!(pair[1].1 - pair[0].1 - pair[0].2, gap * scale);
            }
            for item in [StatusItem::Wifi, StatusItem::Bluetooth] {
                let section = Section::Icon(item);
                let part = Part::Icon(item);
                let left = row.part_left(part, scale).unwrap();
                assert_eq!(part.width_scaled(scale), 32.0 * scale);
                assert_eq!(row.section_at(left, scale), section);
                assert_eq!(row.section_at(left + 16.0 * scale, scale), section);
                assert_eq!(
                    row.part_hit(left + 31.0 * scale, 28.0 * scale, &[part], scale),
                    Some(part)
                );
                // 20-DIP glyph in a centered 28-DIP cell stays within the slot.
                assert!(2.0 * scale + 28.0 * scale <= part.width_scaled(scale));
            }
            let bt = row.section_left(Section::Icon(StatusItem::Bluetooth), scale).unwrap();
            assert_eq!(
                row.section_target(Section::Icon(StatusItem::Wifi), bt + 16.0 * scale, scale),
                Section::Icon(StatusItem::Bluetooth)
            );
        }
    }

    #[test]
    fn placements_and_cells_keep_home_order() {
        let names = |values: &[&str]| values.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let placement = StatusPlacement::new(
            &names(&["wifi", "bad", "wifi", "sound"]),
            &names(&["wifi", "battery", "battery"]),
        );
        assert_eq!(placement.names(true), ["sound", "wifi"]);
        assert_eq!(placement.names(false), ["battery"]);
        assert!(!placement.visible(StatusItem::Bluetooth));
        // Launcher, clock and padding take 152; the status group 48; own icons 32 with
        // 4 between them; a 9 separator before the clock and each status part.
        for (group, icons, scale, width) in [
            ([false; 4], [false; 4], 1.0, 161.0),
            ([true; 4], [false; 4], 1.0, 218.0),
            ([true; 4], [false; 4], 2.0, 436.0),
            ([false; 4], [true; 4], 1.0, 310.0),
            ([true, true, false, false], [false, false, true, true], 1.0, 295.0),
        ] {
            let row = RowLayout {
                launcher: true,
                percent_width: 28.0,
                apps: AppLayout { count: 0, pinned: 0 },
                order: DEFAULT_ORDER,
                tray: None,
                status: StatusPlacement { group, icons },
            };
            assert_eq!(row.width(scale), width);
        }
        for mask in 0u8..16 {
            let group = std::array::from_fn(|i| mask & (1 << i) != 0);
            let cells = status_cells(group);
            assert_eq!(cells.len(), mask.count_ones() as usize);
            for (at, &(item, x, y, size)) in cells.iter().enumerate() {
                assert!(group[item as usize]);
                assert!(x + size <= STATUS_W && y + size <= HEIGHT);
                match cells.len() {
                    1 => assert_eq!((x, y, size), (10.0, 14.0, 28.0)),
                    2 => assert_eq!((x, y, size), (4.0 + at as f32 * STATUS_CELL, 18.0, STATUS_CELL)),
                    _ => assert_eq!((x, y), [(4., 8.), (24., 8.), (4., 28.), (24., 28.)][item as usize]),
                }
            }
            for icons_mask in 0u8..16 {
                let icons = std::array::from_fn(|i| !group[i] && icons_mask & (1 << i) != 0);
                let row = RowLayout {
                    launcher: true,
                    percent_width: 28.0,
                    apps: AppLayout { count: 0, pinned: 0 },
                    order: DEFAULT_ORDER,
                    tray: None,
                    status: StatusPlacement { group, icons },
                };
                for scale in [0.75, 1.0, 1.25, 2.0] {
                    assert_eq!(row.part_left(Part::Status, scale).is_some(), mask != 0);
                    for item in STATUS_ITEMS {
                        let part = Part::Icon(item);
                        assert_eq!(row.part_left(part, scale).is_some(), icons[item as usize]);
                        if let Some(left) = row.part_left(part, scale) {
                            assert_eq!(
                                row.part_hit(left + OWN_ICON_W * scale / 2.0, HEIGHT * scale / 2.0, &[part], scale),
                                Some(part)
                            );
                        }
                    }
                }
            }
        }
        assert_eq!(
            section_order(["wifi", "wifi", "bad", "sound"]).map(Section::name),
            [
                "launcher",
                "apps",
                "tray",
                "status",
                "wifi",
                "bluetooth",
                "clock",
                "sound",
                "battery"
            ]
        );
    }

    #[test]
    fn section_names_and_moves_keep_every_block_once() {
        assert_eq!(section_order([]), DEFAULT_ORDER);
        assert_eq!(
            section_order(["clock", "bad", "clock", "apps"]),
            [
                Section::Launcher,
                Section::Clock,
                Section::Apps,
                Section::Tray,
                Section::Status,
                Section::Icon(StatusItem::Sound),
                Section::Icon(StatusItem::Battery),
                Section::Icon(StatusItem::Wifi),
                Section::Icon(StatusItem::Bluetooth),
            ]
        );
        for source in DEFAULT_ORDER {
            for target in DEFAULT_ORDER {
                let mut order = DEFAULT_ORDER;
                move_section(&mut order, source, target);
                assert_eq!(order.iter().filter(|&&item| item == source).count(), 1);
                assert_eq!(
                    order.iter().position(|&item| item == source),
                    DEFAULT_ORDER.iter().position(|&item| item == target)
                );
                assert_eq!(section_order(order.map(Section::name)), order);
            }
        }
    }

    #[test]
    fn row_geometry_hits_and_gaps_follow_every_order() {
        fn permutations(order: &mut [Section; 9], at: usize, check: &impl Fn([Section; 9])) {
            if at == 5 {
                check(*order);
                return;
            }
            for index in at..5 {
                order.swap(at, index);
                permutations(order, at + 1, check);
                order.swap(at, index);
            }
        }
        let mut order = DEFAULT_ORDER;
        order.swap(4, 8);
        permutations(&mut order, 0, &|order| {
            for scale in [0.75, 1.0, 1.25, 2.0] {
                for tray in [
                    None,
                    Some(TrayLayout {
                        inline: 0,
                        overflow: false,
                    }),
                    Some(TrayLayout {
                        inline: 0,
                        overflow: true,
                    }),
                    Some(TrayLayout {
                        inline: 3,
                        overflow: false,
                    }),
                    Some(TrayLayout {
                        inline: 3,
                        overflow: true,
                    }),
                ] {
                    for (count, pinned) in [(0, 0), (4, 0), (4, 2), (4, 4)] {
                        let row = RowLayout {
                            launcher: true,
                            percent_width: 28.0,
                            status: StatusPlacement::default(),
                            apps: AppLayout { count, pinned },
                            order,
                            tray,
                        };
                        let parts = parts(tray);
                        let mut end = pad(scale);
                        for (index, (section, left, width)) in row.sections(scale).enumerate() {
                            assert_eq!(left, end + if index == 0 { 0.0 } else { separator_width(scale) });
                            assert_eq!(row.section_at(left + width / 2.0, scale), section);
                            if index > 0 {
                                let gap = left - separator_width(scale) / 2.0;
                                assert_eq!(row.hit(gap, 10.0, scale), None);
                                assert_eq!(row.part_hit(gap, 10.0, &parts, scale), None);
                            }
                            end = left + width;
                        }
                        assert_eq!(row.width(scale), end + pad(scale));
                        for index in 0..=count {
                            let x = row.left(index, scale) + slot(scale) / 2.0;
                            assert_eq!(row.hit(x, 10.0, scale), Some(index));
                            assert_eq!(row.part_hit(x, 10.0, &parts, scale), None);
                        }
                        for part in &parts {
                            let x = row.part_left(*part, scale).unwrap() + part.width_scaled(scale) / 2.0;
                            assert_eq!(row.part_hit(x, 10.0, &parts, scale), Some(*part));
                            assert_eq!(row.hit(x, 10.0, scale), None);
                        }
                        if count > 0 {
                            let x = row.left(1, scale) + slot(scale) / 2.0;
                            assert_eq!(row.drop_target(x, scale, 7, 7 + pinned).unwrap().index, 7);
                        }
                    }
                }
            }
        });
    }

    #[test]
    fn section_drag_crosses_centers_without_bouncing_back() {
        for source in DEFAULT_ORDER {
            for target in DEFAULT_ORDER {
                let mut row = RowLayout {
                    launcher: true,
                    percent_width: 28.0,
                    status: StatusPlacement {
                        group: [true; 4],
                        icons: [true; 4],
                    },
                    apps: AppLayout { count: 8, pinned: 2 },
                    order: DEFAULT_ORDER,
                    tray: Some(TrayLayout {
                        inline: 2,
                        overflow: true,
                    }),
                };
                let (_, left, width) = row.sections(1.0).find(|&(item, _, _)| item == target).unwrap();
                let from = row.order.iter().position(|&item| item == source).unwrap();
                let to = row.order.iter().position(|&item| item == target).unwrap();
                let x = left + width / 2.0 + if from > to { -0.1 } else { 0.1 };
                let selected = row.section_target(source, x, 1.0);
                assert_eq!(selected, target);
                move_section(&mut row.order, source, selected);
                assert_eq!(row.section_target(source, x, 1.0), source);
            }
        }
    }

    #[test]
    fn matrix_cells_fit_and_hit_one_slot() {
        let parts = parts(None);
        for scale in [0.75, 1.0, 1.25, 2.0] {
            let row = RowLayout {
                launcher: true,
                percent_width: 28.0,
                status: StatusPlacement::default(),
                apps: AppLayout { count: 0, pinned: 0 },
                order: DEFAULT_ORDER,
                tray: None,
            };
            let left = row.part_left(Part::Status, scale).unwrap();
            for (i, expected) in [(4.0, 8.0), (24.0, 8.0), (4.0, 28.0), (24.0, 28.0)]
                .into_iter()
                .enumerate()
            {
                let (x, y) = status_cell(i);
                assert_eq!((x, y), expected);
                assert!(x + STATUS_CELL <= STATUS_W && y + STATUS_CELL <= HEIGHT);
                assert_eq!(
                    row.part_hit(left + (x + 10.0) * scale, (y + 10.0) * scale, &parts, scale),
                    Some(Part::Status)
                );
            }
        }
    }

    #[test]
    fn drag_slots_and_group_edges_scale_and_scroll() {
        for size in [24.0, 32.0, 40.0] {
            for dpi in [96.0, 144.0, 192.0] {
                let scale = layout_scale(size);
                let layout = AppLayout { count: 4, pinned: 2 };
                let target = |x: f32| layout.drop_target(x * dpi / 96.0 / (dpi / 96.0), scale, 3, 5).unwrap();
                assert_eq!(target(-100.0), DropTarget { index: 3, pinned: true });
                for index in 1..=4 {
                    let x = layout.left(index, scale) + slot(scale) / 2.0;
                    assert_eq!(
                        target(x),
                        DropTarget {
                            index: index - 1 + 3,
                            pinned: index <= 2
                        }
                    );
                }
                let boundary = layout.left(3, scale) - separator_width(scale) / 2.0;
                assert_eq!(target(boundary - 0.1), DropTarget { index: 5, pinned: true });
                assert!(!target(boundary).pinned);
                assert_eq!(
                    target(10000.0),
                    DropTarget {
                        index: 6,
                        pinned: false
                    }
                );
                let empty = AppLayout { count: 0, pinned: 0 };
                assert_eq!(empty.slot_at(10.0, scale), None);
                let all = AppLayout { count: 2, pinned: 2 };
                let end = all.left(2, scale) + slot(scale);
                assert!(all.drop_target(end - 0.1, scale, 0, 2).unwrap().pinned);
                assert!(!all.drop_target(end, scale, 0, 2).unwrap().pinned);
                let none = AppLayout { count: 2, pinned: 0 };
                let start = none.left(1, scale) + slot(scale) / 2.0;
                assert!(none.drop_target(start - 0.1, scale, 0, 0).unwrap().pinned);
                assert!(!none.drop_target(start, scale, 0, 0).unwrap().pinned);
                assert!(!none.drop_target(100.0, scale, 4, 2).unwrap().pinned);
            }
        }
    }

    #[test]
    fn drops_pin_unpin_and_keep_group_order() {
        let mut apps = vec!["a", "b", "c", "d"];
        let pins = move_app(&mut apps, 3, DropTarget { index: 2, pinned: true }, 2);
        assert_eq!((apps.clone(), pins), (vec!["a", "b", "d", "c"], 3));
        let pins = move_app(
            &mut apps,
            0,
            DropTarget {
                index: 3,
                pinned: false,
            },
            pins,
        );
        assert_eq!((apps.clone(), pins), (vec!["b", "d", "c", "a"], 2));
        let pins = move_app(&mut apps, 1, DropTarget { index: 0, pinned: true }, pins);
        assert_eq!((apps.clone(), pins), (vec!["d", "b", "c", "a"], 2));
        let pins = move_app(
            &mut apps,
            3,
            DropTarget {
                index: 2,
                pinned: false,
            },
            pins,
        );
        assert_eq!((apps.clone(), pins), (vec!["d", "b", "a", "c"], 2));
        // A z-order refresh retains the dragged running order and saved pins.
        let refreshed = stable_order(apps, vec!["c", "b", "a"], |a, b| a == b);
        assert_eq!(pinned_first(["d", "b"], refreshed, |a, b| a == b), ["d", "b", "a", "c"]);
        let mut closed = vec!["closed", "running"];
        let pins = move_app(
            &mut closed,
            0,
            DropTarget {
                index: 1,
                pinned: false,
            },
            1,
        );
        closed.retain(|app| *app != "closed");
        assert_eq!(pinned_first([], closed, |a, b| a == b), ["running"]);
        assert_eq!(pins, 0);
        let mut apps = vec![1, 2];
        move_item(&mut apps, 5, 0);
        move_item(&mut apps, 0, 5);
        assert_eq!(apps, [1, 2]);
    }

    #[test]
    fn pins_precede_running_apps_without_duplicates() {
        assert_eq!(
            pinned_first(["c", "a", "closed"], vec!["b", "a", "c", "d"], |a, b| a == b),
            ["c", "a", "closed", "b", "d"]
        );
        assert_eq!(pinned_first([], vec!["b", "a"], |a, b| a == b), ["b", "a"]);
    }

    #[test]
    fn pin_divider_geometry_and_hits_agree() {
        for scale in [0.75, 1.0, 1.25, 1.5, 2.0] {
            for (count, pinned) in [(0, 0), (3, 0), (3, 3), (3, 1), (3, 2)] {
                let layout = AppLayout { count, pinned };
                assert_eq!(layout.divider(), pinned > 0 && pinned < count);
                for i in 0..=count {
                    let x = layout.left(i, scale);
                    assert_eq!(layout.hit(x, 0.0, scale), Some(i));
                    assert_eq!(layout.hit(x + slot(scale) - 0.5, height(scale) - 0.5, scale), Some(i));
                    assert_eq!(layout.hit(x, height(scale), scale), None);
                }
                if layout.divider() {
                    let gap = left_scaled(pinned + 1, scale);
                    assert_eq!(layout.hit(gap, 10.0, scale), None);
                    assert_eq!(layout.hit(gap + separator_width(scale) - 0.1, 10.0, scale), None);
                }
            }
        }
    }

    #[test]
    fn window_list_fits_whole_rows_with_padding_at_each_scale() {
        for (scale, padding, available, expected) in [
            (1., 0., -10, 0),
            (1., 0., 0, 0),
            (1., 3., 6, 0),
            (1., 3., 27, 0),
            (1., 3., 28, 1),
            (1., 3., 29, 1),
            (1.25, 3., 62, 1),
            (1.25, 3., 63, 2),
            (1.25, 3., 64, 2),
            (1.5, 8., 89, 1),
            (1.5, 8., 90, 2),
            (1.5, 8., 91, 2),
            (1.75, 0., 76, 1),
            (1.75, 0., 77, 2),
            (1.75, 0., 78, 2),
            (2., 3., 451, 9),
            (2., 3., 452, 10),
            (2., 3., 453, 10),
        ] {
            assert_eq!(window_list_rows(available, scale, padding), expected);
        }
    }

    #[test]
    fn preview_fit_preserves_portrait_landscape_and_empty_sources() {
        assert_eq!(preview_fit(1920, 1080, 200, 112), (199, 112));
        assert_eq!(preview_fit(100, 200, 200, 112), (56, 112));
        assert_eq!(preview_fit(100, 100, 200, 112), (112, 112));
        assert_eq!(preview_fit(0, 100, 200, 112), (0, 0));
        assert_eq!(preview_fit(100, 100, 0, 112), (0, 0));
    }

    #[test]
    fn preview_geometry_and_close_hits() {
        let widths = [144.0, 260.0];
        assert_eq!(thumbnail_hit(6.0, 6.0, &widths, 1.0), Some(0));
        assert_eq!(thumbnail_hit(150.0, 6.0, &widths, 1.0), None);
        assert_eq!(thumbnail_hit(156.0, 6.0, &widths, 1.0), Some(1));
        assert_eq!(thumbnail_hit(416.0, 6.0, &widths, 1.0), None);
        assert_eq!(thumbnail_hit(6.0, 0.0, &widths, 1.0), None);
        assert!(thumbnail_close_hit(149.0, 7.0, &widths, 0, 1.0));
        assert!(!thumbnail_close_hit(149.0, 40.0, &widths, 0, 1.0));
        assert_eq!(thumbnail_tile_width(0, 0), 200.0);
        assert_eq!(thumbnail_tile_width(100, 900), THUMB_MIN_W);
        assert_eq!(thumbnail_tile_width(900, 100), THUMB_MAX_W);
        assert_eq!(thumbnail_tile_width(0, 100), THUMB_DEFAULT_W);
        assert_eq!(thumbnail_tile_width(100, 0), THUMB_DEFAULT_W);
        assert_eq!(thumbnail_tile_width(1600, 900), 212.0);
    }

    #[test]
    fn preview_pixels_agree_with_tile_close_and_image_bounds() {
        // Real aspect ratios produce fractional widths even before DPI scaling.
        let widths = [thumbnail_tile_width(1366, 768), thumbnail_tile_width(1024, 768)];
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for column in 0..widths.len() {
                let tile = thumbnail_rect(&widths, column, scale);
                let image = thumbnail_preview_rect(&widths, column, scale);
                let close = thumbnail_close_rect(&widths, column, scale);
                for edges in [tile, image, close] {
                    for edge in edges {
                        assert!((edge * scale - (edge * scale).round()).abs() < 0.001);
                    }
                }
                let [left, top, right, bottom] = tile.map(|edge| (edge * scale).round() as i32);
                let [cl, ct, cr, cb] = close.map(|edge| (edge * scale).round() as i32);
                // Compare every physical pixel across the title, including its boundaries.
                for x in left - 1..=right {
                    for y in [top - 1, top, cb - 1, cb, bottom - 1, bottom] {
                        let x_dip = x as f32 / scale;
                        let y_dip = y as f32 / scale;
                        assert_eq!(
                            thumbnail_hit(x_dip, y_dip, &widths, scale) == Some(column),
                            (left..right).contains(&x) && (top..bottom).contains(&y)
                        );
                        assert_eq!(
                            thumbnail_close_hit(x_dip, y_dip, &widths, column, scale),
                            (cl..cr).contains(&x) && (ct..cb).contains(&y)
                        );
                    }
                }
                let [il, it, ir, ib] = image.map(|edge| (edge * scale).round() as i32);
                assert!(il >= left && ir <= right && it >= top && ib <= bottom);
                assert!(il < ir && it < ib);
            }
        }
    }

    #[test]
    fn overflow_has_no_tile_or_close_action() {
        let widths = [THUMB_MIN_W, THUMB_MAX_W];
        for scale in [1.0, 1.25, 1.5] {
            let available = thumbnail_width(&widths[..1], true, scale);
            let count = thumbnail_columns(available, scale, &widths);
            assert_eq!(count, 1);
            let visible = &widths[..count];
            let [left, top, right, bottom] = thumbnail_rect(visible, count, scale);
            assert!((right * scale).round() as i32 <= available);
            let (x, y) = ((left + right) / 2.0, (top + bottom) / 2.0);
            assert_eq!(thumbnail_hit(x, y, visible, scale), None);
            assert!(!thumbnail_close_hit(right - 1.0, top + 1.0, visible, count, scale));
            assert_eq!(
                thumbnail_columns(thumbnail_width(&widths[..1], true, scale) - 1, scale, &widths),
                0
            );
        }
        assert_eq!(thumbnail_columns(0, 1.0, &[]), 0);
        assert!(!thumbnail_close_hit(0.0, 0.0, &[], 0, 1.0));
    }

    #[test]
    fn window_order_survives_focus_close_and_new_instances() {
        let initial = stable_order(vec![10, 20], vec![20, 10, 30], |a, b| a == b);
        assert_eq!(initial, [10, 20, 30]);
        let closed = stable_order(initial, vec![30, 10], |a, b| a == b);
        assert_eq!(closed, [10, 30]);
        assert_eq!(stable_order(closed, vec![20, 30, 10], |a, b| a == b), [10, 30, 20]);
    }

    #[test]
    fn variable_previews_and_overflow_fit_at_each_dpi() {
        let widths = [144.0, 212.0, 260.0];
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let full = thumbnail_width(&widths, false, scale);
            assert_eq!(thumbnail_columns(full, scale, &widths), 3);
            assert_eq!(thumbnail_columns(full - 1, scale, &widths), 2);
            let overflow = thumbnail_width(&widths[..1], true, scale);
            assert_eq!(thumbnail_columns(overflow, scale, &widths), 1);
            assert!(overflow < thumbnail_width(&widths[..2], false, scale));
            assert_eq!(thumbnail_columns(0, scale, &widths), 0);
        }
    }

    #[test]
    fn window_list_modes_follow_the_selected_policy() {
        assert!(show_window_list(WindowListMode::Always, 1));
        assert!(show_window_list(WindowListMode::Always, 3));
        assert!(!show_window_list(WindowListMode::Multiple, 1));
        assert!(show_window_list(WindowListMode::Multiple, 2));
        assert!(show_window_list(WindowListMode::Thumbnails, 1));
        assert!(show_window_list(WindowListMode::Thumbnails, 2));
        assert!(!show_window_list(WindowListMode::Thumbnails, 0));
        assert!(!show_window_list(WindowListMode::Off, 1));
        assert!(!show_window_list(WindowListMode::Off, 2));
        assert!(!show_window_list(WindowListMode::Always, 0));
    }

    #[test]
    fn hidden_search_button_takes_no_space_and_no_hit() {
        let row = |launcher| RowLayout {
            launcher,
            percent_width: 28.0,
            status: StatusPlacement::default(),
            apps: AppLayout { count: 2, pinned: 0 },
            order: DEFAULT_ORDER,
            tray: None,
        };
        let (shown, hidden) = (row(true), row(false));
        assert_eq!(shown.section_left(Section::Launcher, 1.0), Some(pad(1.0)));
        assert_eq!(hidden.section_left(Section::Launcher, 1.0), None);
        assert_eq!(hidden.left(1, 1.0), pad(1.0));
        assert!(hidden.width(1.0) < shown.width(1.0));
        assert_eq!(shown.hit(pad(1.0) + 1.0, 10.0, 1.0), Some(0));
        assert_eq!(hidden.hit(pad(1.0) + 1.0, 10.0, 1.0), Some(1));
    }

    #[test]
    fn app_icon_pixel_size_scales_with_dpi() {
        assert_eq!(icon_pixels(96, 24.0), 24);
        assert_eq!(icon_pixels(144, DEFAULT_APP_ICON_SIZE), 48);
        assert_eq!(icon_pixels(192, MAX_APP_ICON_SIZE), 80);
    }
    #[test]
    fn dock_geometry_scales_with_app_icon_size() {
        let small = layout_scale(MIN_APP_ICON_SIZE);
        let normal = layout_scale(DEFAULT_APP_ICON_SIZE);
        let large = layout_scale(MAX_APP_ICON_SIZE);
        assert_eq!((small, normal, large), (0.75, 1.0, 1.25));
        assert_eq!(height(small), 42.0);
        assert_eq!(slot(small), 36.0);
        assert_eq!(height(large), 70.0);
        assert_eq!(slot(large), 60.0);

        for scale in [small, normal, large] {
            let row = RowLayout {
                launcher: true,
                percent_width: 28.0,
                status: StatusPlacement::default(),
                apps: AppLayout { count: 2, pinned: 1 },
                order: DEFAULT_ORDER,
                tray: None,
            };
            assert_eq!(row.width(scale), row.width(1.0) * scale);
            let x = left_scaled(1, scale) + slot(scale) / 2.0;
            assert_eq!(hit_scaled(x, height(scale) / 2.0, 2, scale), Some(1));
        }
    }

    #[test]
    fn scaled_slot_edges_match_hit_targets() {
        for (size, first, second, bottom) in [
            (24., 6., 42., 42.),
            (28., 7., 49., 49.),
            (32., 8., 56., 56.),
            (36., 9., 63., 63.),
            (40., 10., 70., 70.),
        ] {
            let scale = layout_scale(size);
            assert_eq!(left_scaled(0, scale), first);
            assert_eq!(left_scaled(1, scale), second);
            assert_eq!(height(scale), bottom);
            assert_eq!(hit_scaled(first, 0., 8, scale), Some(0));
            assert_eq!(hit_scaled(second - 0.5, bottom - 0.5, 8, scale), Some(0));
            assert_eq!(hit_scaled(second, 0., 8, scale), Some(1));
            assert_eq!(hit_scaled(first - 0.5, 10., 8, scale), None);
            assert_eq!(hit_scaled(first, bottom, 8, scale), None);
        }
    }

    #[test]
    fn slide_endpoints_and_reversal_are_continuous() {
        assert_eq!(slide_value(1.0, 0.0, 0.0), 1.0);
        assert_eq!(slide_value(1.0, 0.0, 1.0), 0.0);
        let midway = slide_value(0.0, 1.0, 0.4);
        assert_eq!(slide_value(midway, 0.0, 0.0), midway);
        assert!(slide_value(midway, 0.0, 0.1) < midway);
        assert_eq!(slide_value(0.0, 1.0, 2.0), 1.0);
        // A reversed slide starts anywhere, and still ends exactly at rest.
        for i in 0..=1000 {
            let from = i as f32 / 1000.0;
            for to in [0.0, 1.0] {
                assert_eq!(slide_value(from, to, 1.0), to);
                assert_eq!(slide_value(from, to, 1.3), to);
            }
        }
    }

    #[test]
    fn slide_in_has_a_small_settle_overshoot_but_slide_out_does_not() {
        let in_peak = slide_value(1.0, 0.0, 0.65);
        assert!(in_peak < 0.0);
        assert!(in_peak > -0.06);

        let out_midpoint = slide_value(0.0, 1.0, 0.65);
        assert!((0.0..=1.0).contains(&out_midpoint));
    }
    #[test]
    fn stable_order_keeps_first_seen_positions() {
        let previous = vec!["a", "b", "c"];
        // Focusing c makes it first in z-order; it must stay third.
        let current = vec!["c", "a", "d", "b"];
        assert_eq!(stable_order(previous, current, |a, b| a == b), ["a", "b", "c", "d"]);
        // Closed apps drop out and leaving ones keep their relative order.
        assert_eq!(stable_order(vec!["a", "b"], vec!["b", "c"], |a, b| a == b), ["b", "c"]);
    }
    #[test]
    fn matches_full_paths_and_store_ids() {
        let apps = vec![
            AppEntry {
                aliases: Vec::new(),
                id: "{folder}\\a.exe".into(),
                path: Some(r"C:\Apps\a.exe".into()),
                name: "A".into(),
            },
            AppEntry {
                aliases: Vec::new(),
                id: "Package!App".into(),
                path: None,
                name: "Store".into(),
            },
        ];
        assert_eq!(match_app(&apps, r"\\?\C:\APPS\A.EXE", None).unwrap().name, "A");
        assert!(match_app(&apps, r"D:\Other\a.exe", None).is_none());
        assert_eq!(
            match_app(&apps, r"C:\Windows\ApplicationFrameHost.exe", Some("package!app"))
                .unwrap()
                .name,
            "Store"
        );
        assert!(match_app(&apps, "", None).is_none());
    }
    #[test]
    fn matches_store_apps_by_package_folder() {
        let terminal = r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal_1.24.12741.0_x64__8wekyb3d8bbwe\WindowsTerminal.exe";
        assert_eq!(
            package_family(terminal).as_deref(),
            Some("Microsoft.WindowsTerminal_8wekyb3d8bbwe")
        );
        assert_eq!(package_family(r"C:\Windows\System32\cmd.exe"), None);
        assert_eq!(package_family(r"C:\Program Files\WindowsApps\NoPublisher\a.exe"), None);
        let apps = vec![
            AppEntry {
                aliases: Vec::new(),
                id: r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\cmd.exe".into(),
                path: Some(r"C:\Windows\System32\cmd.exe".into()),
                name: "Command Prompt".into(),
            },
            AppEntry {
                aliases: Vec::new(),
                id: "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".into(),
                path: None,
                name: "Terminal".into(),
            },
        ];
        // Terminal's windows report no AppUserModelID; its folder still finds it.
        assert_eq!(match_app(&apps, terminal, None).unwrap().name, "Terminal");
        // A window with an ID of its own is never matched by folder.
        assert!(match_app(&apps, terminal, Some("Some.Other!App")).is_none());
    }
    #[test]
    fn a_package_with_several_apps_matches_only_by_id() {
        let python = |app: &str| AppEntry {
            aliases: Vec::new(),
            id: format!("PythonSoftwareFoundation.Python.3.13_qbz5n2kfra8p0!{app}"),
            path: None,
            name: app.into(),
        };
        let apps = vec![python("Python"), python("Idle")];
        let exe = r"C:\Program Files\WindowsApps\PythonSoftwareFoundation.Python.3.13_3.13.2544.0_x64__qbz5n2kfra8p0\pythonw3.13.exe";
        // The folder cannot tell IDLE from Python, so it does not pick one.
        assert!(match_app(&apps, exe, None).is_none());
        assert!(package_app(&apps, "PythonSoftwareFoundation.Python.3.13_qbz5n2kfra8p0").is_none());
        // The process's ID names the app exactly.
        let idle = "PythonSoftwareFoundation.Python.3.13_qbz5n2kfra8p0!Idle";
        assert_eq!(match_app(&apps, exe, Some(idle)).unwrap().name, "Idle");
    }
    #[test]
    fn an_aumid_pin_keeps_its_hidden_app_identity() {
        let path = r"C:\Program Files\WindowsApps\Package_1.0_x64__publisher\app.exe";
        let mut pins = vec![AppEntry {
            aliases: Vec::new(),
            id: "Package_publisher!Hidden".into(),
            path: Some(path.into()),
            name: "Hidden app".into(),
        }];
        let apps = vec![AppEntry {
            aliases: Vec::new(),
            id: "Package_publisher!Visible".into(),
            path: None,
            name: "Visible app".into(),
        }];
        assert!(!migrate_packaged_pins(&mut pins, &apps));
        assert_eq!(pins[0].id, "Package_publisher!Hidden");
        assert_eq!(pins[0].path.as_deref(), Some(path));
    }

    #[test]
    fn old_pins_into_a_package_folder_move_to_the_app_id() {
        let terminal = r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal_1.24.12741.0_x64__8wekyb3d8bbwe\WindowsTerminal.exe";
        let notepad = AppEntry {
            aliases: Vec::new(),
            id: r"C:\Windows\notepad.exe".into(),
            path: Some(r"C:\Windows\notepad.exe".into()),
            name: "Notepad".into(),
        };
        let apps = vec![AppEntry {
            aliases: Vec::new(),
            id: "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".into(),
            path: None,
            name: "Terminal".into(),
        }];
        let old = AppEntry {
            aliases: Vec::new(),
            id: terminal.into(),
            path: Some(terminal.into()),
            name: "WindowsTerminal".into(),
        };
        let mut pins = vec![old.clone(), notepad.clone(), old.clone()];
        assert!(migrate_packaged_pins(&mut pins, &apps));
        assert_eq!(pins.len(), 2);
        assert_eq!(pins[0].id, "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App");
        assert_eq!((pins[0].path.as_deref(), pins[0].name.as_str()), (None, "Terminal"));
        assert_eq!(pins[1].id, notepad.id);
        // Nothing left to move, and an app missing from the index keeps its pin.
        assert!(!migrate_packaged_pins(&mut pins, &apps));
        let mut pins = vec![old];
        assert!(!migrate_packaged_pins(&mut pins, &[]));
        assert_eq!(pins[0].name, "WindowsTerminal");
    }
    #[test]
    fn wheel_steps_volume_by_two_percent_within_range() {
        assert_eq!(wheel_volume(50, 120), (52, 0));
        assert_eq!(wheel_volume(50, -360), (44, 0));
        assert_eq!(wheel_volume(99, 120), (100, 0));
        assert_eq!(wheel_volume(1, -120), (0, 0));
        // Precision touchpads send fractions of a notch, which add up.
        assert_eq!(wheel_volume(50, 40), (50, 40));
        assert_eq!(wheel_volume(50, 40 + 40), (51, 20));
        assert_eq!(wheel_volume(50, -70), (49, -10));
    }
    #[test]
    fn wheel_switches_one_desktop_a_notch() {
        // Down and touchpad swipes right go to the desktop on the right.
        assert_eq!(wheel_desktop(0, -120), (Some(true), 0));
        assert_eq!(wheel_desktop(0, 120), (Some(false), 0));
        // A fast flick still switches only once.
        assert_eq!(wheel_desktop(0, -480), (Some(true), 0));
        // Precision touchpads send fractions of a notch, which add up.
        assert_eq!(wheel_desktop(0, -50), (None, -50));
        assert_eq!(wheel_desktop(-100, -50), (Some(true), 0));
        // Turning back starts over.
        assert_eq!(wheel_desktop(-100, 30), (None, 30));
    }
    #[test]
    fn tray_sits_between_apps_and_status() {
        let tray = parts(Some(TrayLayout {
            inline: 2,
            overflow: true,
        }));
        assert_eq!(
            tray,
            [Part::Chevron, Part::Tray(0), Part::Tray(1), Part::Status, Part::Clock]
        );
        let row = RowLayout {
            launcher: true,
            percent_width: 28.0,
            status: StatusPlacement::default(),
            apps: AppLayout { count: 2, pinned: 0 },
            order: DEFAULT_ORDER,
            tray: Some(TrayLayout {
                inline: 2,
                overflow: true,
            }),
        };
        let chevron = row.part_left(Part::Chevron, 1.0).unwrap();
        assert_eq!(chevron, 170.0);
        assert_eq!(row.part_left(Part::Tray(0), 1.0), Some(198.0));
        assert_eq!(row.part_hit(chevron + 1.0, 20.0, &tray, 1.0), Some(Part::Chevron));
        let status = row.part_left(Part::Status, 1.0).unwrap();
        assert_eq!(status, 271.0);
        assert_eq!(row.part_hit(status - 1.0, 20.0, &tray, 1.0), None);
        // Inline icons are capped; hidden icons still need the chevron.
        assert_eq!(
            parts(Some(TrayLayout {
                inline: 9,
                overflow: true
            }))
            .len(),
            8
        );
        assert_eq!(
            parts(Some(TrayLayout {
                inline: 0,
                overflow: true
            })),
            [Part::Chevron, Part::Status, Part::Clock]
        );
    }
    #[test]
    fn tray_without_overflow_has_no_chevron_or_extra_gap() {
        let row = |inline, overflow| RowLayout {
            launcher: false,
            apps: AppLayout { count: 0, pinned: 0 },
            order: DEFAULT_ORDER,
            tray: Some(TrayLayout { inline, overflow }),
            status: StatusPlacement::default(),
            percent_width: 28.0,
        };
        for (inline, overflow, width, status_left) in [
            (0, false, 161.0, 8.0),
            (0, true, 198.0, 45.0),
            (1, false, 202.0, 49.0),
            (2, false, 234.0, 81.0),
            (5, false, 330.0, 177.0),
            (5, true, 358.0, 205.0),
        ] {
            let row = row(inline, overflow);
            assert_eq!(row.width(1.0), width);
            assert_eq!(row.part_left(Part::Status, 1.0), Some(status_left));
        }
        let empty = row(0, false);
        assert_eq!(parts(empty.tray), [Part::Status, Part::Clock]);
        assert_eq!(empty.section_left(Section::Tray, 1.0), None);
        assert_eq!(empty.part_left(Part::Chevron, 1.0), None);
        assert_eq!(empty.part_left(Part::Tray(0), 1.0), None);
        let shown = row(2, false);
        let shown_parts = parts(shown.tray);
        assert_eq!(shown_parts, [Part::Tray(0), Part::Tray(1), Part::Status, Part::Clock]);
        assert_eq!(shown.part_left(Part::Chevron, 1.0), None);
        assert_eq!(shown.part_left(Part::Tray(0), 1.0), Some(8.0));
        assert_eq!(shown.part_left(Part::Tray(1), 1.0), Some(40.0));
        assert_eq!(shown.part_hit(8.0, 20.0, &shown_parts, 1.0), Some(Part::Tray(0)));
        assert_eq!(shown.part_hit(40.0, 20.0, &shown_parts, 1.0), Some(Part::Tray(1)));
        assert_eq!(shown.part_hit(72.0, 20.0, &shown_parts, 1.0), None);
        assert_eq!(shown.width(1.5), 351.0);
        assert_eq!(shown.part_left(Part::Tray(1), 1.5), Some(60.0));
        assert_eq!(parts(None), [Part::Status, Part::Clock]);
    }
    #[test]
    fn flyout_grid_wraps_at_five() {
        assert_eq!(flyout_size(0), (0., 0.));
        assert_eq!(flyout_size(1), (56., 56.));
        assert_eq!(flyout_size(3), (136., 56.));
        assert_eq!(flyout_size(6), (216., 96.));
        assert_eq!(flyout_cell(6), (48., 48.));
        assert_eq!(flyout_hit(49., 49., 7), Some(6));
        assert_eq!(flyout_hit(49., 49., 6), None);
        assert_eq!(flyout_hit(7., 10., 3), None);
        assert_eq!(flyout_hit(209., 10., 9), None);
    }

    #[test]
    fn the_gap_below_the_dock_scales_and_stays_in_range() {
        assert_eq!(margin(MARGIN, 1.0), 9.0);
        assert_eq!(margin(0.0, 1.25), 0.0);
        assert_eq!(margin(8.0, 0.75), 6.0);
        assert_eq!(margin(100.0, 1.0), MAX_MARGIN);
    }
}

/// Maximized custom-frame windows may fill the monitor when no space is reserved.
/// Keep a detected fullscreen window fullscreen after its reserved space is released.
pub fn covers_screen(
    rect: windows::Win32::Foundation::RECT,
    screen: windows::Win32::Foundation::RECT,
    work: windows::Win32::Foundation::RECT,
    maximized: bool,
    was_fullscreen: bool,
) -> bool {
    let covers = rect.left <= screen.left
        && rect.top <= screen.top
        && rect.right >= screen.right
        && rect.bottom >= screen.bottom;
    covers && (!maximized || (rect == screen && (work != screen || was_fullscreen)))
}
#[cfg(test)]
mod fullscreen_tests {
    use super::*;
    use windows::Win32::Foundation::RECT;
    const SCREEN: RECT = RECT {
        left: -1920,
        top: 0,
        right: 0,
        bottom: 1080,
    };
    #[test]
    fn maximized_custom_frame_in_autohide_is_not_fullscreen() {
        assert!(!covers_screen(SCREEN, SCREEN, SCREEN, true, false));
        let borders = RECT {
            left: -1928,
            top: -8,
            right: 8,
            bottom: 1088,
        };
        assert!(!covers_screen(borders, SCREEN, SCREEN, true, false));
    }
    #[test]
    fn borderless_fullscreen_fills_monitor() {
        assert!(covers_screen(SCREEN, SCREEN, SCREEN, false, false));
        assert!(!covers_screen(
            RECT { bottom: 1000, ..SCREEN },
            SCREEN,
            SCREEN,
            false,
            false
        ));
    }
    #[test]
    fn fullscreen_survives_releasing_reserved_space() {
        let reserved = RECT { bottom: 1000, ..SCREEN };
        let detected = covers_screen(SCREEN, SCREEN, reserved, true, false);
        assert!(detected);
        assert!(covers_screen(SCREEN, SCREEN, SCREEN, true, detected));
        assert!(!covers_screen(reserved, SCREEN, SCREEN, true, detected));
    }
}
