//! The 12-byte report the panel understands. Pure functions, no I/O.
//!
//! ```text
//! byte  0..1   header      0x55 0xAA
//! byte  2..4   command     0x01 0x01 0x06
//! byte  5..7   CPU temp    tens, ones, tenths (each 0x00-0x09)
//! byte  8..10  GPU temp    tens, ones, tenths
//! byte  11     checksum    sum(bytes 0..10) & 0xFF
//! ```

const HEADER: [u8; 2] = [0x55, 0xAA];
const COMMAND: [u8; 3] = [0x01, 0x01, 0x06];

/// A digit triple of 0xEE blanks that half of the panel: it shows no digits.
const BLANK: [u8; 3] = [0xEE, 0xEE, 0xEE];

/// Payload length, not counting the report-ID byte hidraw wants in front.
pub const PACKET_LEN: usize = 12;

/// Degrees Celsius, or `None` to blank that half of the panel.
pub type Reading = Option<f64>;

/// Splits a temperature into tens, ones and tenths. The digits are raw values
/// (44.3 °C is `[4, 4, 3]`), not ASCII.
fn digits(r: Reading) -> [u8; 3] {
    match r {
        Some(c) if c.is_finite() => {
            // Clamp before casting: three digits hold 00.0-99.9, and `as`
            // saturates floats but wraps integers. Halves round away from
            // zero (44.25 shows 44.3), as in the Go port; the Python daemon
            // rounds them to even (44.2).
            let tenths = (c.clamp(0.0, 99.9) * 10.0).round() as u16;
            [
                (tenths / 100) as u8,
                (tenths / 10 % 10) as u8,
                (tenths % 10) as u8,
            ]
        }
        // NaN or infinity cannot be shown honestly; blank rather than guess.
        _ => BLANK,
    }
}

/// Builds the full packet for one update of the panel.
pub fn build_packet(cpu: Reading, gpu: Reading) -> [u8; PACKET_LEN] {
    let mut p = [0u8; PACKET_LEN];
    p[0..2].copy_from_slice(&HEADER);
    p[2..5].copy_from_slice(&COMMAND);
    p[5..8].copy_from_slice(&digits(cpu));
    p[8..11].copy_from_slice(&digits(gpu));
    p[11] = checksum(&p[..11]);
    p
}

/// Low byte of the sum. A plain `+` on u8 would overflow on these eleven
/// bytes and panic in debug builds.
fn checksum(body: &[u8]) -> u8 {
    body.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vectors() {
        let cases = [
            (
                "both",
                Some(44.3),
                Some(42.0),
                [0x55, 0xAA, 0x01, 0x01, 0x06, 4, 4, 3, 4, 2, 0, 0x18],
            ),
            (
                "blank",
                None,
                None,
                [
                    0x55, 0xAA, 0x01, 0x01, 0x06, 0xEE, 0xEE, 0xEE, 0xEE, 0xEE, 0xEE, 0x9B,
                ],
            ),
            (
                "cpu only",
                Some(44.3),
                None,
                [
                    0x55, 0xAA, 0x01, 0x01, 0x06, 4, 4, 3, 0xEE, 0xEE, 0xEE, 0xDC,
                ],
            ),
            (
                "gpu only",
                None,
                Some(42.0),
                [
                    0x55, 0xAA, 0x01, 0x01, 0x06, 0xEE, 0xEE, 0xEE, 4, 2, 0, 0xD7,
                ],
            ),
        ];
        for (name, cpu, gpu, want) in cases {
            assert_eq!(
                build_packet(cpu, gpu),
                want,
                "{name}: got {:02X?}",
                build_packet(cpu, gpu)
            );
        }
    }

    #[test]
    fn digits_round_and_clamp() {
        let cases: [(Reading, [u8; 3]); 15] = [
            (Some(44.3), [4, 4, 3]),
            (Some(7.0), [0, 7, 0]),
            (Some(44.31), [4, 4, 3]),
            (Some(44.36), [4, 4, 4]),
            (Some(44.375), [4, 4, 4]), // k10temp reports in 1/8 °C steps
            (Some(44.25), [4, 4, 3]),  // an exact half: away from zero
            (Some(44.75), [4, 4, 8]),
            (Some(9.96), [1, 0, 0]),
            (Some(0.0), [0, 0, 0]),
            (Some(99.9), [9, 9, 9]),
            (Some(99.96), [9, 9, 9]),
            (Some(150.0), [9, 9, 9]),
            (Some(-5.0), [0, 0, 0]),
            (Some(-0.04), [0, 0, 0]),
            (None, BLANK),
        ];
        for (input, want) in cases {
            assert_eq!(digits(input), want, "digits({input:?})");
        }
    }

    #[test]
    fn non_finite_blanks() {
        assert_eq!(digits(Some(f64::NAN)), BLANK);
        assert_eq!(digits(Some(f64::INFINITY)), BLANK);
        assert_eq!(digits(Some(f64::NEG_INFINITY)), BLANK);
    }

    #[test]
    fn checksum_matches_body_everywhere() {
        // Every displayable value in tenths, on both halves.
        for tenths in 0..=999 {
            let t = Some(f64::from(tenths) / 10.0);
            let p = build_packet(t, t);
            let sum: u32 = p[..11].iter().map(|&b| u32::from(b)).sum();
            assert_eq!(sum as u8, p[11], "checksum for {t:?}");
            assert!(
                p[5..11].iter().all(|&d| d <= 9),
                "digit out of range for {t:?}"
            );
        }
    }
}
