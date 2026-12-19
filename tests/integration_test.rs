// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]

use std::time::Duration;
use systemd_timers::{parse_timer_unit, parse_timespan};

#[test]
fn parse_timespan_and_timer_unit() {
    // Arrange
    let unit = "[Timer]\nOnBootSec=5m\nOnUnitActiveSec=1h\n";

    // Act
    let span = parse_timespan("5min").expect("parse 5min");
    let parsed = parse_timer_unit("sigma-cleanup.timer", unit);

    // Assert
    assert_eq!(span, Duration::from_secs(300));
    assert_eq!(parsed.name, "sigma-cleanup.timer");
}
