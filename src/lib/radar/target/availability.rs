//! Whether a radar has the inputs target tracking needs, and what to tell the
//! user when it does not.

use std::collections::HashMap;

use crate::stream::{NotificationMethod, NotificationState};

/// The `targetTracking` control's values, by index. Every value from
/// [`FIRST_UNAVAILABLE`] on means tracking cannot work at all.
pub(crate) const TARGET_TRACKING_VALUES: [&str; 5] = [
    "Available",
    "CPA/TCPA unavailable: no speed and course over ground",
    "Unavailable: no GPS position",
    "Unavailable: no true heading",
    "Unavailable: no GPS position or true heading",
];
const AVAILABLE: i32 = 0;
const NO_MOTION: i32 = 1;
const NO_POSITION: i32 = 2;
const NO_HEADING: i32 = 3;
const NO_POSITION_OR_HEADING: i32 = 4;
pub(crate) const FIRST_UNAVAILABLE: i32 = NO_POSITION;
/// What every value from [`FIRST_UNAVAILABLE`] on starts with; the rest is
/// the reason.
pub(crate) const UNAVAILABLE_PREFIX: &str = "Unavailable: ";

/// The `targetTracking` control's descriptions, as `new_map` takes them.
pub(crate) fn target_tracking_descriptions() -> HashMap<i32, String> {
    TARGET_TRACKING_VALUES
        .iter()
        .enumerate()
        .map(|(i, name)| (i as i32, name.to_string()))
        .collect()
}

/// Whether a radar has a true heading for its echoes: navdata has one, or the
/// radar's own spokes carried one the last time it swept. In standby there
/// are no spokes to show the radar's own heading, which on many radars
/// (Navico from NMEA 2000, for one) is the only heading there is.
pub(crate) fn has_true_heading(navdata_heading: bool, last_sweep_had_radar_heading: bool) -> bool {
    navdata_heading || last_sweep_had_radar_heading
}

/// The inputs target tracking needs that a radar lacks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MissingInputs {
    /// Own-ship position: without it no echo can be placed on the chart.
    pub position: bool,
    /// True heading: without it no echo has a true bearing.
    pub heading: bool,
    /// Own-ship speed and course over ground: tracking works without them,
    /// but CPA and TCPA cannot be calculated.
    pub motion: bool,
}

impl MissingInputs {
    /// What a radar lacks, from what it has. A shore-based radar
    /// has no own ship to close on, so its lack of motion is no loss.
    pub fn of(has_position: bool, has_heading: bool, has_motion: bool, stationary: bool) -> Self {
        MissingInputs {
            position: !has_position,
            heading: !has_heading,
            motion: !has_motion && !stationary,
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == MissingInputs::default()
    }

    /// The `targetTracking` control value for a radar lacking these inputs.
    pub fn target_tracking(&self) -> i32 {
        match (self.position, self.heading) {
            (true, true) => NO_POSITION_OR_HEADING,
            (true, false) => NO_POSITION,
            (false, true) => NO_HEADING,
            (false, false) if self.motion => NO_MOTION,
            (false, false) => AVAILABLE,
        }
    }

    /// The notification for a radar lacking these inputs, or `None` when it
    /// lacks nothing. Missing position or heading stops tracking altogether,
    /// an alarm; missing motion only costs CPA and TCPA, a warning. Visual
    /// only: it is repeated every revolution, and a client that sounds each
    /// update would never stop.
    pub(super) fn notification(
        &self,
        radar_key: &str,
    ) -> Option<(NotificationState, Vec<NotificationMethod>, String)> {
        let mut missing = Vec::new();
        if self.position {
            missing.push("no GPS position");
        }
        if self.heading {
            missing.push("no true heading (a magnetic heading needs magnetic variation)");
        }
        if self.motion {
            missing.push("no speed and course over ground");
        }
        let missing = missing.join(", ");

        if self.position || self.heading {
            Some((
                NotificationState::Alarm,
                vec![NotificationMethod::Visual],
                format!(
                    "Radar {}: target tracking unavailable: {}",
                    radar_key, missing
                ),
            ))
        } else if self.motion {
            Some((
                NotificationState::Warn,
                vec![NotificationMethod::Visual],
                format!("Radar {}: CPA/TCPA unavailable: {}", radar_key, missing),
            ))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_radar_with_every_input_lacks_nothing() {
        let missing = MissingInputs::of(true, true, true, false);
        assert!(missing.is_empty());
        assert!(missing.notification("nav1").is_none());
    }

    #[test]
    fn no_position_stops_tracking_and_says_why() {
        let (state, method, message) = MissingInputs::of(false, true, true, false)
            .notification("nav1")
            .unwrap();
        assert_eq!(state, NotificationState::Alarm);
        assert_eq!(method, vec![NotificationMethod::Visual]);
        assert_eq!(
            message,
            "Radar nav1: target tracking unavailable: no GPS position"
        );
    }

    #[test]
    fn every_missing_input_is_named() {
        let (_, _, message) = MissingInputs::of(false, false, false, false)
            .notification("nav1")
            .unwrap();
        assert!(message.contains("no GPS position"));
        assert!(message.contains("no true heading"));
        assert!(message.contains("no speed and course over ground"));
    }

    #[test]
    fn no_motion_only_costs_cpa() {
        let (state, method, message) = MissingInputs::of(true, true, false, false)
            .notification("nav1")
            .unwrap();
        assert_eq!(state, NotificationState::Warn);
        assert_eq!(method, vec![NotificationMethod::Visual]);
        assert_eq!(
            message,
            "Radar nav1: CPA/TCPA unavailable: no speed and course over ground"
        );
    }

    #[test]
    fn a_shore_radar_needs_no_motion() {
        assert!(MissingInputs::of(true, true, false, true).is_empty());
    }

    fn tracking(has_position: bool, has_heading: bool, has_motion: bool) -> &'static str {
        let value =
            MissingInputs::of(has_position, has_heading, has_motion, false).target_tracking();
        TARGET_TRACKING_VALUES[value as usize]
    }

    #[test]
    fn target_tracking_names_what_is_missing() {
        assert_eq!(tracking(true, true, true), "Available");
        assert_eq!(
            tracking(true, true, false),
            "CPA/TCPA unavailable: no speed and course over ground"
        );
        assert_eq!(tracking(false, true, true), "Unavailable: no GPS position");
        assert_eq!(tracking(true, false, true), "Unavailable: no true heading");
        assert_eq!(
            tracking(false, false, true),
            "Unavailable: no GPS position or true heading"
        );
    }

    /// Without position or heading nothing is tracked, so the lack of
    /// motion on top of it changes nothing worth saying.
    #[test]
    fn missing_motion_does_not_hide_a_worse_lack() {
        assert_eq!(tracking(false, true, false), "Unavailable: no GPS position");
        assert_eq!(tracking(true, false, false), "Unavailable: no true heading");
    }

    #[test]
    fn only_missing_position_or_heading_makes_tracking_unavailable() {
        let value = |p, h, m| MissingInputs::of(p, h, m, false).target_tracking();
        assert!(value(true, true, true) < FIRST_UNAVAILABLE);
        assert!(value(true, true, false) < FIRST_UNAVAILABLE);
        assert!(value(false, true, true) >= FIRST_UNAVAILABLE);
        assert!(value(true, false, true) >= FIRST_UNAVAILABLE);
    }

    fn standby_tracking(navdata_heading: bool, last_sweep_had_radar_heading: bool) -> &'static str {
        let has_heading = has_true_heading(navdata_heading, last_sweep_had_radar_heading);
        let value = MissingInputs::of(true, has_heading, true, false).target_tracking();
        TARGET_TRACKING_VALUES[value as usize]
    }

    #[test]
    fn a_navdata_heading_is_a_true_heading() {
        assert_eq!(standby_tracking(true, false), "Available");
    }

    /// A radar whose heading reaches it only with its spokes keeps it in
    /// standby, where it sends none.
    #[test]
    fn the_last_sweep_radar_heading_is_a_true_heading() {
        assert_eq!(standby_tracking(false, true), "Available");
    }

    #[test]
    fn neither_leaves_no_true_heading() {
        assert_eq!(
            standby_tracking(false, false),
            "Unavailable: no true heading"
        );
    }

    #[test]
    fn every_value_has_a_description() {
        let descriptions = target_tracking_descriptions();
        assert_eq!(descriptions.len(), TARGET_TRACKING_VALUES.len());
        assert_eq!(
            descriptions[&FIRST_UNAVAILABLE],
            "Unavailable: no GPS position"
        );
    }
}
