//! Out-of-limits checking.
//!
//! XTCE 1.2 defines `<DefaultAlarm><StaticAlarmRanges>` and `<ValidRangeSet>` on parameter
//! types, which `xtce-model` parses into [`xtce_model::AlarmRanges`] and
//! [`xtce_model::ValidRangeSet`]. [`LimitSet::from_db`] seeds a session's limits from those
//! XTCE definitions, and an operator's JSON limits file can override any parameter via
//! [`LimitSet::merge`]. For full six-level OMG XTCE 1.2 alarm evaluation (including exclusive
//! bounds) and `<ValidRangeSet>` inspection on decoded samples, use [`evaluate_sample_alarm`]
//! and [`is_sample_within_valid_range`].
//!
//! The states are ordered, `Unknown < Nominal < Warning < Alarm`, so a display summarising a
//! group of parameters takes the maximum and gets the answer an operator expects.

use std::collections::HashMap;

pub use xtce_decode::AlarmLevel;
use xtce_model::{NumericRange, ParamId, XtceDb};

use crate::sample::Sample;
use crate::value::Value;

/// Where a value sits relative to its limits.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub enum LimitState {
    /// No limit is defined for this parameter, or the value is not numeric.
    #[default]
    Unknown,
    /// Inside every limit.
    Nominal,
    /// Outside a warning limit.
    Warning,
    /// Outside an alarm limit.
    Alarm,
}

impl LimitState {
    /// Whether this state should draw the operator's eye.
    #[must_use]
    pub const fn is_violation(self) -> bool {
        matches!(self, Self::Warning | Self::Alarm)
    }

    /// Maps an OMG XTCE 1.2 [`AlarmLevel`] onto the station's four-state [`LimitState`].
    ///
    /// `Watch` and `Warning` collapse to [`LimitState::Warning`]; `Distress`, `Critical` and
    /// `Severe` collapse to [`LimitState::Alarm`].
    #[must_use]
    pub const fn from_alarm_level(level: AlarmLevel) -> Self {
        match level {
            AlarmLevel::Normal => Self::Nominal,
            AlarmLevel::Watch | AlarmLevel::Warning => Self::Warning,
            AlarmLevel::Distress | AlarmLevel::Critical | AlarmLevel::Severe => Self::Alarm,
        }
    }

    /// A short label for a status column.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unknown => "—",
            Self::Nominal => "ok",
            Self::Warning => "WARN",
            Self::Alarm => "ALARM",
        }
    }
}

/// A range with either end optional.
///
/// Both ends are inclusive: XTCE's alarm ranges carry their own exclusivity flags, and a
/// ground station that guesses differently from the flight software reports an alarm the
/// spacecraft does not have. Inclusive is the choice; it is written down here so the day a
/// definition says otherwise, this is the line to change.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Range {
    /// Values below this are outside.
    pub low: Option<f64>,
    /// Values above this are outside.
    pub high: Option<f64>,
}

impl Range {
    /// A range bounded at both ends.
    #[must_use]
    pub const fn new(low: f64, high: f64) -> Self {
        Self {
            low: Some(low),
            high: Some(high),
        }
    }

    /// Whether a value is inside this range.
    ///
    /// A NaN is inside nothing — it fails both comparisons, which is the answer that shows the
    /// operator a value it cannot check rather than a clean one.
    #[must_use]
    pub fn contains(&self, value: f64) -> bool {
        if value.is_nan() {
            return false;
        }
        self.low.is_none_or(|low| value >= low) && self.high.is_none_or(|high| value <= high)
    }

    /// Whether either end is set.
    #[must_use]
    pub const fn is_set(&self) -> bool {
        self.low.is_some() || self.high.is_some()
    }
}

/// The warning and alarm ranges for one parameter.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Limit {
    /// The inner range: outside it is a warning.
    pub warning: Range,
    /// The outer range: outside it is an alarm.
    pub alarm: Range,
}

impl Limit {
    /// Where a value sits.
    ///
    /// The alarm range is checked first, so a file whose ranges are the wrong way round — the
    /// warning range wider than the alarm range — still reports the more serious state rather
    /// than silently reporting the milder one.
    #[must_use]
    pub fn evaluate(&self, value: f64) -> LimitState {
        if value.is_nan() {
            return LimitState::Unknown;
        }
        if self.alarm.is_set() && !self.alarm.contains(value) {
            return LimitState::Alarm;
        }
        if self.warning.is_set() && !self.warning.contains(value) {
            return LimitState::Warning;
        }
        if self.alarm.is_set() || self.warning.is_set() {
            LimitState::Nominal
        } else {
            LimitState::Unknown
        }
    }
}

/// Limits for a whole definition, keyed by qualified parameter name.
#[derive(Clone, Debug, Default)]
pub struct LimitSet {
    entries: HashMap<String, Limit>,
}

impl LimitSet {
    /// An empty set. Every parameter is [`LimitState::Unknown`] against it.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Populates limits from every parameter's XTCE `<DefaultAlarm><StaticAlarmRanges>` in `db`.
    ///
    /// Each entry is keyed by the parameter's qualified name. `WarningRange` (falling back to
    /// `WatchRange`) maps to [`Limit::warning`], and `CriticalRange` (falling back to
    /// `DistressRange`, then `SevereRange`) maps to [`Limit::alarm`]. Bounds are projected onto
    /// [`Range`]'s inclusive endpoints; use [`evaluate_sample_alarm`] when exact six-level
    /// OMG XTCE 1.2 severity or exclusive bounds are required.
    #[must_use]
    pub fn from_db(db: &XtceDb) -> Self {
        let mut set = Self::new();
        for (index, parameter) in db.parameters().iter().enumerate() {
            let Ok(raw_index) = u32::try_from(index) else {
                break;
            };
            let param_id = ParamId::new(raw_index);
            let Some(ty) = db.type_of(param_id) else {
                continue;
            };
            let Some(alarms) = ty.default_alarm.as_ref() else {
                continue;
            };
            if alarms.is_empty() {
                continue;
            }
            let warning = alarms
                .warning
                .or(alarms.watch)
                .map(range_from_xtce)
                .unwrap_or_default();
            let alarm = alarms
                .critical
                .or(alarms.distress)
                .or(alarms.severe)
                .map(range_from_xtce)
                .unwrap_or_default();
            if warning.is_set() || alarm.is_set() {
                set.insert(db.name(parameter.qualified_name), Limit { warning, alarm });
            }
        }
        set
    }

    /// Overlays `overrides` onto this set, replacing any existing entry with the same parameter
    /// name.
    pub fn merge(&mut self, overrides: Self) {
        self.entries.extend(overrides.entries);
    }

    /// Adds or replaces the limit for a parameter.
    pub fn insert(&mut self, name: impl Into<String>, limit: Limit) {
        self.entries.insert(name.into(), limit);
    }

    /// The limit for a parameter, if one is defined.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Limit> {
        self.entries.get(name)
    }

    /// Where a value sits, by parameter name.
    ///
    /// A non-numeric value is [`LimitState::Unknown`] and not an error: an enumeration has no
    /// order, and a station that coloured a label by its raw integer would be colouring a
    /// number the operator is not looking at.
    #[must_use]
    pub fn evaluate(&self, name: &str, value: &Value) -> LimitState {
        let Some(limit) = self.entries.get(name) else {
            return LimitState::Unknown;
        };
        let Some(number) = value.as_f64() else {
            return LimitState::Unknown;
        };
        limit.evaluate(number)
    }

    /// Every parameter that has limits.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Limit)> {
        self.entries
            .iter()
            .map(|(name, limit)| (name.as_str(), limit))
    }

    /// How many parameters have limits.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no limits are defined.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Projects an XTCE [`NumericRange`] onto a [`Range`]'s optional low/high endpoints.
fn range_from_xtce(range: NumericRange) -> Range {
    Range {
        low: range.min_inclusive.or(range.min_exclusive),
        high: range.max_inclusive.or(range.max_exclusive),
    }
}

/// Evaluates an owned decoded [`Sample`] against its XTCE `<DefaultAlarm><StaticAlarmRanges>`.
///
/// Uses the sample's calibrated engineering value when numeric, falling back to the raw value
/// otherwise — matching [`xtce_decode::ParameterValue::alarm_level`]. Returns
/// [`AlarmLevel::Normal`] when the parameter type declares no default alarm or the value is
/// non-numeric.
#[must_use]
pub fn evaluate_sample_alarm(db: &XtceDb, sample: &Sample) -> AlarmLevel {
    let Some(ty) = db.type_of(sample.parameter) else {
        return AlarmLevel::Normal;
    };
    let Some(alarms) = ty.default_alarm.as_ref() else {
        return AlarmLevel::Normal;
    };
    let Some(number) = sample.eng.as_f64().or_else(|| sample.raw.as_f64()) else {
        return AlarmLevel::Normal;
    };
    alarms.evaluate(number)
}

/// Returns `true` if an owned decoded [`Sample`] satisfies its XTCE `<ValidRangeSet>`, or if
/// the parameter type declares no valid range constraints.
///
/// Honours `validRangeAppliesToCalibrated` (`true` checks engineering value with raw fallback;
/// `false` checks raw value), matching [`xtce_decode::ParameterValue::is_within_valid_range`].
#[must_use]
pub fn is_sample_within_valid_range(db: &XtceDb, sample: &Sample) -> bool {
    let Some(ty) = db.type_of(sample.parameter) else {
        return true;
    };
    let Some(valid_range) = ty.valid_range.as_ref() else {
        return true;
    };
    let number = if valid_range.applies_to_calibrated {
        sample.eng.as_f64().or_else(|| sample.raw.as_f64())
    } else {
        sample.raw.as_f64()
    };
    number.is_none_or(|val| valid_range.is_valid(val))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit() -> Limit {
        Limit {
            warning: Range::new(-10.0, 50.0),
            alarm: Range::new(-20.0, 70.0),
        }
    }

    #[test]
    fn the_bands_nest() {
        let limit = limit();
        assert_eq!(limit.evaluate(20.0), LimitState::Nominal);
        assert_eq!(limit.evaluate(55.0), LimitState::Warning);
        assert_eq!(limit.evaluate(80.0), LimitState::Alarm);
        assert_eq!(limit.evaluate(-15.0), LimitState::Warning);
        assert_eq!(limit.evaluate(-25.0), LimitState::Alarm);
    }

    #[test]
    fn the_edges_are_inside() {
        let limit = limit();
        assert_eq!(limit.evaluate(50.0), LimitState::Nominal);
        assert_eq!(limit.evaluate(70.0), LimitState::Warning);
    }

    #[test]
    fn a_one_sided_range_only_bounds_one_side() {
        let limit = Limit {
            warning: Range {
                low: None,
                high: Some(100.0),
            },
            alarm: Range::default(),
        };
        assert_eq!(limit.evaluate(-1e30), LimitState::Nominal);
        assert_eq!(limit.evaluate(101.0), LimitState::Warning);
    }

    #[test]
    fn nan_is_unknown_not_nominal() {
        assert_eq!(limit().evaluate(f64::NAN), LimitState::Unknown);
        assert!(!Range::new(0.0, 1.0).contains(f64::NAN));
    }

    #[test]
    fn a_parameter_with_no_limit_is_unknown() {
        let mut set = LimitSet::new();
        set.insert("/Sat/TEMP", limit());
        assert_eq!(
            set.evaluate("/Sat/VOLTS", &Value::Float(3.3)),
            LimitState::Unknown
        );
        assert_eq!(
            set.evaluate("/Sat/TEMP", &Value::Float(3.3)),
            LimitState::Nominal
        );
    }

    #[test]
    fn a_label_is_not_coloured_by_its_raw_number() {
        let mut set = LimitSet::new();
        set.insert("/Sat/MODE", limit());
        assert_eq!(
            set.evaluate("/Sat/MODE", &Value::Label(std::sync::Arc::from("SAFE"))),
            LimitState::Unknown
        );
    }

    #[test]
    fn states_order_so_a_group_can_be_summarised() {
        let worst = [LimitState::Nominal, LimitState::Alarm, LimitState::Warning]
            .into_iter()
            .max();
        assert_eq!(worst, Some(LimitState::Alarm));
    }

    const XTCE_ALARM_XML: &str = r#"<xtce:SpaceSystem xmlns:xtce="http://www.omg.org/spec/XTCE/20180204" name="Sat">
      <xtce:TelemetryMetaData>
        <xtce:ParameterTypeSet>
          <xtce:IntegerParameterType name="BusVoltageType">
            <xtce:IntegerDataEncoding sizeInBits="16" encoding="unsigned">
              <xtce:DefaultCalibrator>
                <xtce:PolynomialCalibrator>
                  <xtce:Term exponent="1" coefficient="0.001"/>
                </xtce:PolynomialCalibrator>
              </xtce:DefaultCalibrator>
            </xtce:IntegerDataEncoding>
            <xtce:ValidRangeSet validRangeAppliesToCalibrated="true">
              <xtce:ValidRange minInclusive="18.0" maxInclusive="34.0"/>
            </xtce:ValidRangeSet>
            <xtce:DefaultAlarm>
              <xtce:StaticAlarmRanges>
                <xtce:WatchRange minInclusive="26.0" maxInclusive="29.5"/>
                <xtce:WarningRange minInclusive="24.5" maxInclusive="30.5"/>
                <xtce:DistressRange minInclusive="23.0" maxInclusive="31.5"/>
                <xtce:CriticalRange minInclusive="22.0" maxInclusive="32.0"/>
                <xtce:SevereRange minInclusive="20.0" maxInclusive="33.0"/>
              </xtce:StaticAlarmRanges>
            </xtce:DefaultAlarm>
          </xtce:IntegerParameterType>
          <xtce:IntegerParameterType name="RawCountType">
            <xtce:IntegerDataEncoding sizeInBits="16" encoding="unsigned"/>
            <xtce:ValidRangeSet validRangeAppliesToCalibrated="false">
              <xtce:ValidRange minInclusive="10" maxExclusive="100"/>
            </xtce:ValidRangeSet>
          </xtce:IntegerParameterType>
        </xtce:ParameterTypeSet>
        <xtce:ParameterSet>
          <xtce:Parameter name="VBUS" parameterTypeRef="BusVoltageType"/>
          <xtce:Parameter name="RAWCNT" parameterTypeRef="RawCountType"/>
        </xtce:ParameterSet>
        <xtce:ContainerSet>
          <xtce:SequenceContainer name="Pkt">
            <xtce:EntryList>
              <xtce:ParameterRefEntry parameterRef="VBUS"/>
              <xtce:ParameterRefEntry parameterRef="RAWCNT"/>
            </xtce:EntryList>
          </xtce:SequenceContainer>
        </xtce:ContainerSet>
      </xtce:TelemetryMetaData>
    </xtce:SpaceSystem>"#;

    #[test]
    fn evaluates_xtce_default_alarms_and_valid_ranges_on_owned_samples() {
        let db = XtceDb::from_xml(XTCE_ALARM_XML).expect("loads alarm XML");
        let vbus = db.find_parameter("VBUS").expect("VBUS");
        let rawcnt = db.find_parameter("RAWCNT").expect("RAWCNT");

        let sample_vbus = |mv: u64| Sample {
            parameter: vbus,
            time: crate::Utc::EPOCH,
            raw: Value::Unsigned(mv),
            eng: Value::Float(mv as f64 * 0.001),
        };

        // 28.0 V: nominal, valid
        let ok = sample_vbus(28_000);
        assert!(is_sample_within_valid_range(&db, &ok));
        assert_eq!(evaluate_sample_alarm(&db, &ok), AlarmLevel::Normal);
        assert_eq!(
            LimitState::from_alarm_level(evaluate_sample_alarm(&db, &ok)),
            LimitState::Nominal
        );

        // 25.0 V: Watch
        let watch = sample_vbus(25_000);
        assert!(is_sample_within_valid_range(&db, &watch));
        assert_eq!(evaluate_sample_alarm(&db, &watch), AlarmLevel::Watch);
        assert_eq!(
            LimitState::from_alarm_level(AlarmLevel::Watch),
            LimitState::Warning
        );

        // 24.0 V: Warning
        assert_eq!(
            evaluate_sample_alarm(&db, &sample_vbus(24_000)),
            AlarmLevel::Warning
        );

        // 22.5 V: Distress
        assert_eq!(
            evaluate_sample_alarm(&db, &sample_vbus(22_500)),
            AlarmLevel::Distress
        );
        assert_eq!(
            LimitState::from_alarm_level(AlarmLevel::Distress),
            LimitState::Alarm
        );

        // 21.0 V: Critical
        assert_eq!(
            evaluate_sample_alarm(&db, &sample_vbus(21_000)),
            AlarmLevel::Critical
        );

        // 15.0 V: Severe + outside valid range [18.0, 34.0]
        let severe = sample_vbus(15_000);
        assert!(!is_sample_within_valid_range(&db, &severe));
        assert_eq!(evaluate_sample_alarm(&db, &severe), AlarmLevel::Severe);
        assert_eq!(
            LimitState::from_alarm_level(AlarmLevel::Severe),
            LimitState::Alarm
        );

        // Raw-only valid range [10, 100): eng is ignored when applies_to_calibrated is false.
        let raw_in = Sample {
            parameter: rawcnt,
            time: crate::Utc::EPOCH,
            raw: Value::Unsigned(99),
            eng: Value::Float(9999.0),
        };
        let raw_at_exclusive_max = Sample {
            parameter: rawcnt,
            time: crate::Utc::EPOCH,
            raw: Value::Unsigned(100),
            eng: Value::Float(50.0),
        };
        assert!(is_sample_within_valid_range(&db, &raw_in));
        assert!(!is_sample_within_valid_range(&db, &raw_at_exclusive_max));
        assert_eq!(
            evaluate_sample_alarm(&db, &raw_in),
            AlarmLevel::Normal,
            "parameter without DefaultAlarm is Normal"
        );
    }

    #[test]
    fn limit_set_loads_from_xtce_db_and_accepts_operator_overrides() {
        let db = XtceDb::from_xml(XTCE_ALARM_XML).expect("loads alarm XML");
        let mut set = LimitSet::from_db(&db);
        assert_eq!(set.len(), 1);
        let limit = set.get("/Sat/VBUS").expect("VBUS limit from XTCE");
        assert_eq!(limit.warning, Range::new(24.5, 30.5));
        assert_eq!(limit.alarm, Range::new(22.0, 32.0));
        assert_eq!(
            set.evaluate("/Sat/VBUS", &Value::Float(24.0)),
            LimitState::Warning
        );
        assert_eq!(
            set.evaluate("/Sat/VBUS", &Value::Float(21.5)),
            LimitState::Alarm
        );

        let mut overrides = LimitSet::new();
        overrides.insert(
            "/Sat/VBUS",
            Limit {
                warning: Range::new(25.0, 29.0),
                alarm: Range::new(23.0, 31.0),
            },
        );
        set.merge(overrides);
        assert_eq!(
            set.evaluate("/Sat/VBUS", &Value::Float(24.8)),
            LimitState::Warning
        );
    }
}
