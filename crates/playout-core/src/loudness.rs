//! Loudness normalization model (ADR 0002 §1, §3, §9, §10): presets, settings validation for
//! `PUT /api/loudness`, the measurement snapshot for `GET /api/loudness`, and the gain controller
//! as a pure function of measured short-term loudness and elapsed time.
//!
//! No GStreamer here: `playout-pipeline` feeds `ebur128level` readings into [`GainState::step`]
//! and applies [`GainState::linear`] to its `volume` element.

use serde::{Deserialize, Serialize};

/// Inclusive range of the `custom` integrated-loudness target, LUFS.
pub const CUSTOM_TARGET_LUFS_RANGE: (f64, f64) = (-40.0, -10.0);
/// Inclusive range of the `custom` true-peak ceiling, dBTP.
pub const CUSTOM_TRUE_PEAK_DBTP_RANGE: (f64, f64) = (-9.0, 0.0);

/// Loudness standard (ADR 0002 §1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoudnessPreset {
    /// EBU R128: -23 LUFS, true peak at most -1 dBTP.
    #[default]
    R128,
    /// ATSC A/85: -24 LKFS, true peak at most -2 dBTP.
    A85,
    /// Operator-chosen target (-40..=-10 LUFS) and ceiling (-9..=0 dBTP).
    Custom,
}

impl LoudnessPreset {
    /// Fixed target of a standard preset; `None` for [`Custom`](Self::Custom).
    pub fn target(self) -> Option<LoudnessTarget> {
        match self {
            LoudnessPreset::R128 => Some(LoudnessTarget {
                target_lufs: -23.0,
                true_peak_dbtp: -1.0,
            }),
            LoudnessPreset::A85 => Some(LoudnessTarget {
                target_lufs: -24.0,
                true_peak_dbtp: -2.0,
            }),
            LoudnessPreset::Custom => None,
        }
    }
}

/// Effective (resolved) target loudness and true-peak ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoudnessTarget {
    /// Integrated loudness target, LUFS.
    pub target_lufs: f64,
    /// True-peak ceiling, dBTP.
    pub true_peak_dbtp: f64,
}

/// Body of `PUT /api/loudness` (ADR 0002 §9). Unknown fields are rejected. The default is off
/// with the R128 preset (ADR 0002 §7).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LoudnessSettings {
    /// Apply normalization. Measurement runs regardless (ADR 0002 §2).
    pub enabled: bool,
    /// Standard preset or `custom`.
    pub preset: LoudnessPreset,
    /// Target, LUFS. Only with `custom` (and then required).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_lufs: Option<f64>,
    /// True-peak ceiling, dBTP. Only with `custom` (and then required).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub true_peak_dbtp: Option<f64>,
}

/// Why [`LoudnessSettings`] were rejected. Each variant has a stable [`code`](Self::code) for
/// the `application/problem+json` response.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum LoudnessError {
    /// The body is not valid JSON for the settings model (includes unknown fields).
    #[error("invalid loudness settings json: {0}")]
    Json(String),
    /// `targetLufs` or `truePeakDbtp` given with a standard preset.
    #[error("{field} is only allowed with preset custom")]
    FieldNotAllowed {
        /// JSON field name.
        field: &'static str,
    },
    /// `custom` without `targetLufs` or `truePeakDbtp`.
    #[error("{field} is required with preset custom")]
    FieldRequired {
        /// JSON field name.
        field: &'static str,
    },
    /// A value is outside its allowed inclusive range (or not finite).
    #[error("{field} {value} out of range {min}..={max}")]
    OutOfRange {
        /// JSON field name.
        field: &'static str,
        /// Rejected value.
        value: f64,
        /// Inclusive lower bound.
        min: f64,
        /// Inclusive upper bound.
        max: f64,
    },
}

impl LoudnessError {
    /// Stable machine-readable code.
    pub fn code(&self) -> &'static str {
        match self {
            LoudnessError::Json(_) => "invalid_loudness_settings",
            LoudnessError::FieldNotAllowed { .. } => "loudness_field_not_allowed",
            LoudnessError::FieldRequired { .. } => "loudness_field_required",
            LoudnessError::OutOfRange { .. } => "loudness_out_of_range",
        }
    }
}

fn check_range(
    field: &'static str,
    value: f64,
    (min, max): (f64, f64),
) -> Result<(), LoudnessError> {
    // `contains` is false for NaN, so non-finite values are rejected too.
    if (min..=max).contains(&value) {
        Ok(())
    } else {
        Err(LoudnessError::OutOfRange {
            field,
            value,
            min,
            max,
        })
    }
}

impl LoudnessSettings {
    /// Parse a `PUT /api/loudness` body and [`validate`](Self::validate) it.
    pub fn from_json(s: &str) -> Result<Self, LoudnessError> {
        let v: LoudnessSettings =
            serde_json::from_str(s).map_err(|e| LoudnessError::Json(e.to_string()))?;
        v.validate()?;
        Ok(v)
    }

    /// Validate and return the effective target. Standard presets reject explicit values;
    /// `custom` requires both and checks the inclusive ranges. Validated whether or not
    /// `enabled` is set, so a stored setting is always applicable.
    pub fn validate(&self) -> Result<LoudnessTarget, LoudnessError> {
        match self.preset.target() {
            Some(t) => {
                if self.target_lufs.is_some() {
                    return Err(LoudnessError::FieldNotAllowed {
                        field: "targetLufs",
                    });
                }
                if self.true_peak_dbtp.is_some() {
                    return Err(LoudnessError::FieldNotAllowed {
                        field: "truePeakDbtp",
                    });
                }
                Ok(t)
            }
            None => {
                let target_lufs = self.target_lufs.ok_or(LoudnessError::FieldRequired {
                    field: "targetLufs",
                })?;
                let true_peak_dbtp = self.true_peak_dbtp.ok_or(LoudnessError::FieldRequired {
                    field: "truePeakDbtp",
                })?;
                check_range("targetLufs", target_lufs, CUSTOM_TARGET_LUFS_RANGE)?;
                check_range("truePeakDbtp", true_peak_dbtp, CUSTOM_TRUE_PEAK_DBTP_RANGE)?;
                Ok(LoudnessTarget {
                    target_lufs,
                    true_peak_dbtp,
                })
            }
        }
    }

    /// Effective target of valid settings (same as [`validate`](Self::validate)).
    pub fn effective(&self) -> Result<LoudnessTarget, LoudnessError> {
        self.validate()
    }
}

/// Latest measurement (ADR 0002 §2, §9). A field is `null` when not yet measured or gated as
/// silence (JSON has no `-inf`); use [`measured_value`] to map raw readings.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoudnessMeasured {
    /// Momentary loudness (400 ms), LUFS.
    pub momentary_lufs: Option<f64>,
    /// Short-term loudness (3 s), LUFS.
    pub short_term_lufs: Option<f64>,
    /// Integrated loudness, LUFS.
    pub integrated_lufs: Option<f64>,
    /// Loudness range, LU.
    pub loudness_range_lu: Option<f64>,
    /// True peak, dBTP.
    pub true_peak_dbtp: Option<f64>,
}

/// Map a raw meter reading to a JSON-safe value: non-finite (`-inf` for silence, NaN) is `None`.
pub fn measured_value(raw: f64) -> Option<f64> {
    if raw.is_finite() {
        Some(raw)
    } else {
        None
    }
}

/// Body of `GET /api/loudness` and of the `PUT` response (ADR 0002 §9): the effective settings
/// plus the latest measurement, which is present also when normalization is off.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoudnessState {
    /// Normalization applied.
    pub enabled: bool,
    /// Active preset.
    pub preset: LoudnessPreset,
    /// Effective target, LUFS.
    pub target_lufs: f64,
    /// Effective true-peak ceiling, dBTP.
    pub true_peak_dbtp: f64,
    /// Latest measurement.
    pub measured: LoudnessMeasured,
}

impl LoudnessState {
    /// Combine valid settings with a measurement.
    pub fn new(
        settings: &LoudnessSettings,
        measured: LoudnessMeasured,
    ) -> Result<Self, LoudnessError> {
        let t = settings.validate()?;
        Ok(LoudnessState {
            enabled: settings.enabled,
            preset: settings.preset,
            target_lufs: t.target_lufs,
            true_peak_dbtp: t.true_peak_dbtp,
            measured,
        })
    }
}

/// Tunables of the gain controller (ADR 0002 §3; defaults to be tuned on real playlists).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GainParams {
    /// Lowest gain, dB (default -12).
    pub min_gain_db: f64,
    /// Highest gain, dB (default +12).
    pub max_gain_db: f64,
    /// Maximum rise, dB per second (default 0.5).
    pub slew_up_db_per_s: f64,
    /// Maximum fall, dB per second (default 2).
    pub slew_down_db_per_s: f64,
    /// Short-term loudness below this is silence: the gain is not raised (default -50 LUFS).
    pub silence_gate_lufs: f64,
    /// Gain aimed for at an item boundary, dB (default 0). Clamped to the gain range.
    pub start_gain_db: f64,
}

impl Default for GainParams {
    fn default() -> Self {
        GainParams {
            min_gain_db: -12.0,
            max_gain_db: 12.0,
            slew_up_db_per_s: 0.5,
            slew_down_db_per_s: 2.0,
            silence_gate_lufs: -50.0,
            start_gain_db: 0.0,
        }
    }
}

impl GainParams {
    fn clamp(&self, db: f64) -> f64 {
        db.max(self.min_gain_db).min(self.max_gain_db)
    }
}

/// One controller update.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GainInput {
    /// Effective target, LUFS ([`LoudnessTarget::target_lufs`]).
    pub target_lufs: f64,
    /// Measured short-term loudness, LUFS; `None` (or non-finite) when not measured or silent.
    pub short_term_lufs: Option<f64>,
    /// Seconds since the previous update (negative or NaN counts as 0).
    pub elapsed_s: f64,
    /// An item boundary happened since the previous update: aim for
    /// [`GainParams::start_gain_db`] instead of using this (straddling) measurement.
    pub item_boundary: bool,
}

/// Controller state. Plain data, `Copy`; every update is a pure [`step`](Self::step).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GainState {
    /// Gain currently applied, dB.
    pub gain_db: f64,
    /// Gain the controller is moving towards, dB (already clamped).
    pub desired_db: f64,
}

impl GainState {
    /// Initial state: at the (clamped) start gain, not moving.
    pub fn new(params: &GainParams) -> Self {
        let g = params.clamp(params.start_gain_db);
        GainState {
            gain_db: g,
            desired_db: g,
        }
    }

    /// Advance by one update (ADR 0002 §3):
    /// * at an item boundary the desired gain becomes the start gain (reached through the slew
    ///   limit, never as a step);
    /// * otherwise, with a measurement at or above the silence gate, desired = target - measured,
    ///   clamped to the gain range;
    /// * otherwise (silence or no measurement) the desired gain is kept;
    /// * the applied gain moves towards the desired gain by at most the slew limit for the
    ///   elapsed time, and is never raised while the input is gated as silence.
    pub fn step(self, params: &GainParams, input: GainInput) -> GainState {
        let measured = input.short_term_lufs.filter(|m| m.is_finite());
        let silent = match measured {
            Some(m) => m < params.silence_gate_lufs,
            None => true,
        };
        let desired_db = if input.item_boundary {
            params.clamp(params.start_gain_db)
        } else {
            match measured {
                Some(m) if !silent => params.clamp(input.target_lufs - m),
                _ => self.desired_db,
            }
        };
        let dt = if input.elapsed_s > 0.0 {
            input.elapsed_s
        } else {
            0.0
        };
        let delta = desired_db - self.gain_db;
        let gain_db = if delta > 0.0 {
            if silent {
                self.gain_db
            } else {
                self.gain_db + delta.min(params.slew_up_db_per_s * dt)
            }
        } else {
            self.gain_db - (-delta).min(params.slew_down_db_per_s * dt)
        };
        GainState {
            gain_db: params.clamp(gain_db),
            desired_db,
        }
    }

    /// Applied gain as a linear factor for a `volume` element.
    pub fn linear(&self) -> f64 {
        db_to_linear(self.gain_db)
    }
}

/// Convert dB to a linear amplitude factor.
pub fn db_to_linear(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPS: f64 = 1e-9;

    fn custom(t: f64, p: f64) -> LoudnessSettings {
        LoudnessSettings {
            enabled: true,
            preset: LoudnessPreset::Custom,
            target_lufs: Some(t),
            true_peak_dbtp: Some(p),
        }
    }

    fn input(short_term: Option<f64>, dt: f64) -> GainInput {
        GainInput {
            target_lufs: -23.0,
            short_term_lufs: short_term,
            elapsed_s: dt,
            item_boundary: false,
        }
    }

    #[test]
    fn default_is_off_r128() {
        let s = LoudnessSettings::default();
        assert!(!s.enabled);
        assert_eq!(s.preset, LoudnessPreset::R128);
        assert_eq!(s.validate().unwrap().target_lufs, -23.0);
    }

    #[test]
    fn presets_resolve() {
        let s = LoudnessSettings::from_json(r#"{"enabled":true,"preset":"r128"}"#).unwrap();
        assert_eq!(
            s.effective().unwrap(),
            LoudnessTarget {
                target_lufs: -23.0,
                true_peak_dbtp: -1.0
            }
        );
        let s = LoudnessSettings::from_json(r#"{"enabled":false,"preset":"a85"}"#).unwrap();
        assert_eq!(
            s.effective().unwrap(),
            LoudnessTarget {
                target_lufs: -24.0,
                true_peak_dbtp: -2.0
            }
        );
        let s = LoudnessSettings::from_json(
            r#"{"enabled":true,"preset":"custom","targetLufs":-16,"truePeakDbtp":-1.5}"#,
        )
        .unwrap();
        assert_eq!(
            s.effective().unwrap(),
            LoudnessTarget {
                target_lufs: -16.0,
                true_peak_dbtp: -1.5
            }
        );
        assert!(LoudnessSettings::from_json(r#"{"enabled":true,"preset":"R128"}"#).is_err());
    }

    #[test]
    fn custom_range_edges_inclusive() {
        for (t, p) in [(-40.0, -9.0), (-10.0, 0.0), (-40.0, 0.0), (-10.0, -9.0)] {
            assert!(custom(t, p).validate().is_ok(), "{t} {p}");
        }
        for (t, p, field) in [
            (-40.001, -1.0, "targetLufs"),
            (-9.999, -1.0, "targetLufs"),
            (f64::NAN, -1.0, "targetLufs"),
            (-23.0, -9.001, "truePeakDbtp"),
            (-23.0, 0.001, "truePeakDbtp"),
            (-23.0, f64::INFINITY, "truePeakDbtp"),
        ] {
            let e = custom(t, p).validate().unwrap_err();
            assert!(
                matches!(e, LoudnessError::OutOfRange { field: f, .. } if f == field),
                "{e:?}"
            );
            assert_eq!(e.code(), "loudness_out_of_range");
        }
    }

    #[test]
    fn unknown_fields_rejected() {
        let e = LoudnessSettings::from_json(r#"{"enabled":true,"preset":"r128","gain":3}"#)
            .unwrap_err();
        assert_eq!(e.code(), "invalid_loudness_settings");
        assert!(LoudnessSettings::from_json(r#"{"enabled":true,"preset":"loud"}"#).is_err());
        assert!(LoudnessSettings::from_json(r#"{"preset":"r128"}"#).is_err());
    }

    #[test]
    fn custom_only_fields() {
        let e = LoudnessSettings::from_json(r#"{"enabled":true,"preset":"r128","targetLufs":-23}"#)
            .unwrap_err();
        assert_eq!(
            e,
            LoudnessError::FieldNotAllowed {
                field: "targetLufs"
            }
        );
        let e = LoudnessSettings::from_json(r#"{"enabled":true,"preset":"a85","truePeakDbtp":-2}"#)
            .unwrap_err();
        assert_eq!(e.code(), "loudness_field_not_allowed");
        let e = LoudnessSettings::from_json(r#"{"enabled":true,"preset":"custom"}"#).unwrap_err();
        assert_eq!(
            e,
            LoudnessError::FieldRequired {
                field: "targetLufs"
            }
        );
        let e =
            LoudnessSettings::from_json(r#"{"enabled":true,"preset":"custom","targetLufs":-20}"#)
                .unwrap_err();
        assert_eq!(
            e,
            LoudnessError::FieldRequired {
                field: "truePeakDbtp"
            }
        );
    }

    #[test]
    fn settings_round_trip_camel_case() {
        let s = custom(-20.0, -3.0);
        let v = serde_json::to_value(s).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"enabled":true,"preset":"custom","targetLufs":-20.0,"truePeakDbtp":-3.0})
        );
        let v = serde_json::to_value(LoudnessSettings::default()).unwrap();
        assert_eq!(v, serde_json::json!({"enabled":false,"preset":"r128"}));
    }

    #[test]
    fn measured_serialises_null() {
        let m = LoudnessMeasured {
            short_term_lufs: measured_value(-21.5),
            momentary_lufs: measured_value(f64::NEG_INFINITY),
            ..Default::default()
        };
        let v = serde_json::to_value(m).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "momentaryLufs": null,
                "shortTermLufs": -21.5,
                "integratedLufs": null,
                "loudnessRangeLu": null,
                "truePeakDbtp": null
            })
        );
        let st = LoudnessState::new(&LoudnessSettings::default(), m).unwrap();
        let v = serde_json::to_value(st).unwrap();
        assert_eq!(v["targetLufs"], -23.0);
        assert_eq!(v["truePeakDbtp"], -1.0);
        assert_eq!(v["enabled"], false);
        assert_eq!(v["measured"]["integratedLufs"], serde_json::Value::Null);
    }

    #[test]
    fn gain_is_clamped() {
        let p = GainParams::default();
        // Very quiet programme: wants +33 dB, capped at +12.
        let mut s = GainState::new(&p);
        for _ in 0..100 {
            s = s.step(&p, input(Some(-49.0), 1.0));
        }
        assert_eq!(s.desired_db, 12.0);
        assert!((s.gain_db - 12.0).abs() < EPS);
        // Very loud: wants -23 dB, capped at -12.
        let mut s = GainState::new(&p);
        for _ in 0..100 {
            s = s.step(&p, input(Some(0.0), 1.0));
        }
        assert!((s.gain_db + 12.0).abs() < EPS);
    }

    #[test]
    fn slew_limited_up_and_down() {
        let p = GainParams::default();
        let s0 = GainState::new(&p);
        // Wants +5 dB: rises 0.5 dB/s.
        let s = s0.step(&p, input(Some(-28.0), 1.0));
        assert!((s.gain_db - 0.5).abs() < EPS);
        let s = s.step(&p, input(Some(-28.0), 2.0));
        assert!((s.gain_db - 1.5).abs() < EPS);
        // Wants -5 dB: falls 2 dB/s.
        let s = s0.step(&p, input(Some(-18.0), 1.0));
        assert!((s.gain_db + 2.0).abs() < EPS);
        let s = s.step(&p, input(Some(-18.0), 0.5));
        assert!((s.gain_db + 3.0).abs() < EPS);
        // Never overshoots.
        let s = s0.step(&p, input(Some(-22.0), 10.0));
        assert!((s.gain_db + 1.0).abs() < EPS);
        // No time, no movement; negative time counts as zero.
        assert_eq!(s0.step(&p, input(Some(-18.0), 0.0)).gain_db, 0.0);
        assert_eq!(s0.step(&p, input(Some(-18.0), -3.0)).gain_db, 0.0);
    }

    #[test]
    fn silence_holds_gain() {
        let p = GainParams::default();
        let mut s = GainState::new(&p);
        s = s.step(&p, input(Some(-33.0), 4.0)); // wants +10, at +2
        assert!((s.gain_db - 2.0).abs() < EPS);
        for st in [Some(-50.01), Some(-70.0), None, Some(f64::NEG_INFINITY)] {
            let held = s.step(&p, input(st, 5.0));
            assert_eq!(held.gain_db, s.gain_db, "{st:?}");
            assert_eq!(held.desired_db, s.desired_db);
        }
        // Exactly at the gate is not silence.
        let s2 = s.step(&p, input(Some(-50.0), 1.0));
        assert!((s2.gain_db - 2.5).abs() < EPS);
        // Silence does not stop a fall already under way.
        let mut d = GainState::new(&p);
        d = d.step(&p, input(Some(-13.0), 1.0)); // wants -10, at -2
        let d = d.step(&p, input(None, 1.0));
        assert!((d.gain_db + 4.0).abs() < EPS);
    }

    #[test]
    fn item_boundary_resets_through_slew() {
        let p = GainParams::default();
        let mut s = GainState::new(&p);
        for _ in 0..30 {
            s = s.step(&p, input(Some(-35.0), 1.0));
        }
        assert!((s.gain_db - 12.0).abs() < EPS);
        let b = GainInput {
            item_boundary: true,
            ..input(Some(-35.0), 1.0)
        };
        let s = s.step(&p, b);
        assert_eq!(s.desired_db, 0.0);
        // No step: moved by the down-slew only.
        assert!((s.gain_db - 10.0).abs() < EPS);
        // A boundary that needs a rise also slews (and holds in silence).
        let mut q = GainState::new(&p);
        q = q.step(&p, input(Some(-13.0), 3.0)); // at -6
        let up = q.step(
            &p,
            GainInput {
                item_boundary: true,
                ..input(Some(-30.0), 1.0)
            },
        );
        assert!((up.gain_db + 5.5).abs() < EPS);
        let silent = q.step(
            &p,
            GainInput {
                item_boundary: true,
                ..input(None, 1.0)
            },
        );
        assert!((silent.gain_db + 6.0).abs() < EPS);
        assert_eq!(silent.desired_db, 0.0);
    }

    #[test]
    fn custom_params_and_linear() {
        let p = GainParams {
            min_gain_db: -6.0,
            max_gain_db: 6.0,
            slew_up_db_per_s: 1.0,
            slew_down_db_per_s: 4.0,
            silence_gate_lufs: -60.0,
            start_gain_db: 20.0,
        };
        let s = GainState::new(&p);
        assert_eq!(s.gain_db, 6.0);
        let s = s.step(&p, input(Some(-55.0), 1.0)); // above -60 gate, wants +32 -> 6
        assert_eq!(s.gain_db, 6.0);
        let s = s.step(&p, input(Some(-10.0), 1.0)); // wants -13 -> -6, falls 4
        assert!((s.gain_db - 2.0).abs() < EPS);
        assert!((db_to_linear(0.0) - 1.0).abs() < EPS);
        assert!((db_to_linear(-20.0) - 0.1).abs() < EPS);
        assert!((GainState::new(&GainParams::default()).linear() - 1.0).abs() < EPS);
    }
}
