//! Whether a radar has the inputs target tracking needs, and what to tell the
//! user when it does not.

use crate::stream::{NotificationMethod, NotificationState};

/// The inputs target tracking needs that a radar's last revolution lacked.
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
    /// What a radar lacks, from what its revolution had. A shore-based radar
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
}
