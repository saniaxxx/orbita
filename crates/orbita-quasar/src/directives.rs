//! Processor directive calls and the AAPI directives they produce.
//!
//! The processor answers with `directives: [{name, arguments}]`, where names
//! are the `smart_speaker_*` functions advertised in `prepare`. This module
//! validates the arguments and renders the same client actions as
//! `src/routers/alice/base-provider.ts` and `src/routers/alice/directives.ts`.
//!
//! Unknown functions and invalid arguments are logged and skipped: one bad
//! directive must not break the turn. Music playback is intentionally not
//! advertised because the Rust port has no music backend; the station's own
//! pause/rewind actions do not need one.

use chrono::Utc;
use orbita_proto::n_alice::{
    n_alice_api::{
        TDirective,
        t_directive::{PayloadType, TOnFinishEvent, t_on_finish_event},
    },
    n_data::{
        TAlarm, TTimerDescription, TTimezone,
        t_alarm::{TActivationDay, TDate, TTime, t_activation_day::ActivationDay},
    },
    t_alarm_capability::{
        TAlarmAddDirective, TAlarmCancelDirective, TAlarmStopDirective, TTimerCancelDirective,
        TTimerPauseDirective, TTimerResumeDirective, TTimerSetDirective, TTimerStopDirective,
    },
};
use prost::Message;
use prost_types::{Struct, Value as ProtoValue, value::Kind};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// One directive request from the processor.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct DirectiveCall {
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

/// Values a directive needs from the station session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectiveContext {
    pub timezone_name: String,
    pub timezone_offset_seconds: i64,
}

impl Default for DirectiveContext {
    fn default() -> Self {
        Self {
            timezone_name: "UTC".to_owned(),
            timezone_offset_seconds: 0,
        }
    }
}

const FUNCTION_PREFIX: &str = "smart_speaker_";

/// `prepare.data.directiveFunctions`: the functions this quasar can execute.
pub fn prepare_functions() -> Value {
    let functions = [
        (
            "smart_speaker_alarm_add",
            "Adds alarm to speaker",
            json!({
                "type": "object",
                "properties": {
                    "days": {
                        "type": "array",
                        "items": {
                            "oneOf": [
                                {"type": "integer", "minimum": 1, "maximum": 7},
                                {"type": "object", "required": ["day", "month", "year"], "properties": {
                                    "day": {"type": "integer", "minimum": 1, "maximum": 31},
                                    "month": {"type": "integer", "minimum": 1, "maximum": 12},
                                    "year": {"type": "integer", "minimum": 1}
                                }}
                            ]
                        }
                    },
                    "time": {
                        "type": "object",
                        "required": ["hours", "minutes", "seconds"],
                        "properties": {
                            "hours": {"type": "integer", "minimum": 0, "maximum": 23},
                            "minutes": {"type": "integer", "minimum": 0, "maximum": 59},
                            "seconds": {"type": "integer", "minimum": 0, "maximum": 59}
                        }
                    }
                },
                "required": ["days", "time"]
            }),
        ),
        (
            "smart_speaker_alarm_cancel",
            "Removes specific alarm from speaker",
            json!({"type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}}),
        ),
        (
            "smart_speaker_alarm_stop",
            "Stops running active alarm on speaker",
            json!({"type": "object", "properties": {}}),
        ),
        (
            "smart_speaker_timer_set",
            "Adds timer to speaker",
            json!({"type": "object", "required": ["durationSeconds"], "properties": {"durationSeconds": {"type": "integer"}}}),
        ),
        (
            "smart_speaker_timer_stop",
            "Stops specific timer on speaker",
            json!({"type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}}),
        ),
        (
            "smart_speaker_timer_cancel",
            "Removes specific timer from speaker",
            json!({"type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}}),
        ),
        (
            "smart_speaker_timer_pause",
            "Pauses specific timer on speaker",
            json!({"type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}}),
        ),
        (
            "smart_speaker_timer_resume",
            "Resumes specific timer on speaker",
            json!({"type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}}),
        ),
        (
            "smart_speaker_player_pause",
            "Pause music if it is playing",
            json!({"type": "object", "properties": {}}),
        ),
        (
            "smart_speaker_player_rewind",
            "Rewind music if it is playing",
            json!({
                "type": "object",
                "required": ["amountMs", "direction"],
                "properties": {
                    "amountMs": {"type": "integer", "minimum": 1},
                    "direction": {"type": "string", "enum": ["Forward", "Backward"]}
                }
            }),
        ),
        (
            "smart_speaker_bluetooth",
            "Enable or disable Bluetooth on smart speaker",
            json!({"type": "object", "required": ["enable"], "properties": {"enable": {"type": "boolean"}}}),
        ),
        (
            "smart_speaker_set_sound_volume_louder",
            "Atomically make smart speaker volume louder",
            json!({"type": "object", "properties": {}}),
        ),
        (
            "smart_speaker_set_sound_volume_quieter",
            "Atomically make smart speaker volume quieter",
            json!({"type": "object", "properties": {}}),
        ),
        (
            "smart_speaker_set_sound_volume",
            "Set volume on smart speaker",
            json!({
                "type": "object",
                "required": ["volume"],
                "properties": {"volume": {"type": "integer", "minimum": 1, "maximum": 10}}
            }),
        ),
        (
            "smart_speaker_play_iot_sound",
            "Play IoT power on/power off sound on smart speaker",
            json!({
                "type": "object",
                "required": ["isPowerOn"],
                "properties": {"isPowerOn": {"type": "boolean"}}
            }),
        ),
    ];

    let mut result = Map::new();
    for (name, description, arguments) in functions {
        result.insert(
            name.to_owned(),
            json!({"arguments": arguments, "description": description}),
        );
    }
    Value::Object(result)
}

/// Converts one processor directive call into an AAPI directive.
///
/// Returns `None` for unknown names and arguments that do not fit; callers
/// log and continue.
pub fn convert(call: &DirectiveCall, context: &DirectiveContext) -> Option<TDirective> {
    let name = call
        .name
        .strip_prefix(FUNCTION_PREFIX)
        .unwrap_or(&call.name);

    match name {
        "alarm_add" => {
            let arguments: AlarmAddArgs = parse_arguments(call)?;
            Some(alarm_add(&arguments, context))
        }
        "alarm_cancel" => {
            let arguments: IdArgs = parse_arguments(call)?;
            let payload = TAlarmCancelDirective {
                name: "alarm_cancel_directive".to_owned(),
                alarm_id: arguments.id,
            };
            Some(raw_client_action("alarm_cancel_directive", &payload))
        }
        "alarm_stop" => {
            let payload = TAlarmStopDirective {
                name: "alarm_stop_directive".to_owned(),
                stop_media: Some(true),
            };
            Some(raw_client_action("alarm_stop_directive", &payload))
        }
        "timer_set" => {
            let arguments: DurationArgs = parse_arguments(call)?;
            let seconds = u32::try_from(arguments.duration_seconds).ok()?;
            if seconds == 0 {
                tracing::warn!(?call.arguments, "timer_set with a non-positive duration");
                return None;
            }
            let payload = TTimerSetDirective {
                name: "timer_set_directive".to_owned(),
                timer: Some(TTimerDescription {
                    timer_id: Uuid::new_v4().to_string(),
                    start_timestamp: Utc::now().timestamp().max(0) as u64,
                    duration: seconds,
                    remaining: seconds,
                    ..Default::default()
                }),
            };
            Some(raw_client_action("timer_set_directive", &payload))
        }
        "timer_stop" => {
            let arguments: IdArgs = parse_arguments(call)?;
            let payload = TTimerStopDirective {
                name: "timer_stop_directive".to_owned(),
                timer_id: arguments.id,
            };
            Some(raw_client_action("timer_stop_directive", &payload))
        }
        "timer_cancel" => {
            let arguments: IdArgs = parse_arguments(call)?;
            let payload = TTimerCancelDirective {
                name: "timer_cancel_directive".to_owned(),
                timer_id: arguments.id,
            };
            Some(raw_client_action("timer_cancel_directive", &payload))
        }
        "timer_pause" => {
            let arguments: IdArgs = parse_arguments(call)?;
            let payload = TTimerPauseDirective {
                name: "timer_pause_directive".to_owned(),
                timer_id: arguments.id,
            };
            Some(raw_client_action("timer_pause_directive", &payload))
        }
        "timer_resume" => {
            let arguments: IdArgs = parse_arguments(call)?;
            let payload = TTimerResumeDirective {
                name: "timer_resume_directive".to_owned(),
                timer_id: arguments.id,
            };
            Some(raw_client_action("timer_resume_directive", &payload))
        }
        "player_pause" => Some(struct_client_action(
            "clear_queue",
            Struct::default(),
            Some(true),
        )),
        "player_rewind" => {
            let arguments: RewindArgs = parse_arguments(call)?;
            if !matches!(arguments.direction.as_str(), "Forward" | "Backward") {
                tracing::warn!(?call.arguments, "player_rewind with an unknown direction");
                return None;
            }
            let payload = object([
                ("amount_ms", number(arguments.amount_ms as f64)),
                ("type", string(&arguments.direction)),
            ]);
            Some(struct_client_action(
                "audio_player_rewind",
                payload,
                Some(true),
            ))
        }
        "bluetooth" => {
            let arguments: BluetoothArgs = parse_arguments(call)?;
            let action = if arguments.enable {
                "start_bluetooth"
            } else {
                "stop_bluetooth"
            };
            Some(struct_client_action(action, Struct::default(), None))
        }
        "set_sound_volume_louder" => Some(struct_client_action(
            "sound_louder",
            Struct::default(),
            Some(true),
        )),
        "set_sound_volume_quieter" => Some(struct_client_action(
            "sound_quiter",
            Struct::default(),
            Some(true),
        )),
        "set_sound_volume" => {
            let arguments: VolumeArgs = parse_arguments(call)?;
            let level = arguments.volume.clamp(1, 10);
            let payload = object([
                ("new_level", number(level as f64)),
                ("new_percent_level", number((level * 10) as f64)),
            ]);
            Some(struct_client_action("sound_set_level", payload, Some(true)))
        }
        "play_iot_sound" => {
            let arguments: IoTSoundArgs = parse_arguments(call)?;
            let sound = if arguments.is_power_on {
                "AliceIoTSoundsTurnOn"
            } else {
                "AliceIoTSoundsTurnOff"
            };
            let payload = object([
                ("play_times", number(1.0)),
                ("sound_to_play", string(sound)),
            ]);
            Some(struct_client_action(
                "local_audio_file_play",
                payload,
                Some(true),
            ))
        }
        // Music playback needs a music backend and a queue; it is not
        // advertised in `prepare_functions`.
        "player_play" | "player_next_track" | "player_previous_track" => {
            tracing::warn!(name = %call.name, "music directive is not supported by the Rust quasar");
            None
        }
        _ => {
            tracing::warn!(name = %call.name, "unknown directive function");
            None
        }
    }
}

/// A directive placed first in a `Push`/`AliceResponse` to keep the station's
/// TTS gate open while the response is assembled.
pub fn tts_play_placeholder(on_finish: Option<Struct>) -> TDirective {
    TDirective {
        r#type: "client_action".to_owned(),
        name: "tts_play_placeholder".to_owned(),
        analytics_type: "tts_play_placeholder".to_owned(),
        is_led_silent: true,
        payload_type: Some(PayloadType::Payload(object([(
            "channel",
            string("Dialog"),
        )]))),
        on_finish: on_finish.map(|payload| TOnFinishEvent {
            event: Some(t_on_finish_event::Event::TypedCallbackRequest(payload)),
        }),
        ..Default::default()
    }
}

/// `@@mm_semantic_frame`, used for pushes (`push_tts`) and session control.
pub fn mm_semantic_frame(is_led_silent: bool, payload: Struct) -> TDirective {
    TDirective {
        r#type: "server_action".to_owned(),
        name: "@@mm_semantic_frame".to_owned(),
        is_led_silent,
        payload_type: Some(PayloadType::Payload(payload)),
        ..Default::default()
    }
}

/// The callback the station echoes when it wants the rest of a streamed
/// answer (`continue_session_stage2_semantic_frame`).
pub fn continue_session_stage2(dialog_id: &str) -> Struct {
    nested_struct(
        "typed_semantic_frame",
        nested_struct(
            "continue_session_stage2_semantic_frame",
            object([("dialog_id", string(dialog_id))]),
        ),
    )
}

/// `push_tts` uses the typed TTS semantic frame, like the TypeScript quasar.
pub fn tts_semantic_frame(text: &str) -> Struct {
    object([(
        "typed_semantic_frame",
        ProtoValue {
            kind: Some(Kind::StructValue(object([(
                "tts_semantic_frame",
                ProtoValue {
                    kind: Some(Kind::StructValue(object([("text", string(text))]))),
                },
            )]))),
        },
    )])
}

fn alarm_add(arguments: &AlarmAddArgs, context: &DirectiveContext) -> TDirective {
    let activation_days = arguments
        .days
        .iter()
        .map(|day| TActivationDay {
            activation_day: Some(match *day {
                AlarmDay::Weekday(weekday) => ActivationDay::Weekday(weekday as i32),
                AlarmDay::Date { day, month, year } => {
                    ActivationDay::Date(TDate { year, month, day })
                }
            }),
        })
        .collect();

    let alarm = TAlarm {
        alarm_id: Uuid::new_v4().to_string(),
        local_time: Some(TTime {
            hours: arguments.time.hours,
            minutes: arguments.time.minutes,
            seconds: arguments.time.seconds,
        }),
        timezone: Some(TTimezone {
            timezone_name: context.timezone_name.clone(),
            offset_seconds: context.timezone_offset_seconds,
        }),
        activation_days,
        ..Default::default()
    };
    let payload = TAlarmAddDirective {
        name: "alarm_add_directive".to_owned(),
        alarm: Some(alarm),
    };
    raw_client_action("alarm_add_directive", &payload)
}

/// TextInput commands from the TypeScript `textToDirectiveMap`. The station's
/// typed-text path is a fixed command map, not free-form LLM input.
pub fn text_command(text: &str) -> Option<TDirective> {
    match text.trim().to_lowercase().as_str() {
        "громче" => Some(struct_client_action(
            "sound_louder",
            Struct::default(),
            Some(true),
        )),
        "тише" => Some(struct_client_action(
            "sound_quiter",
            Struct::default(),
            Some(true),
        )),
        "пауза" | "стоп" | "хватит" => Some(struct_client_action(
            "clear_queue",
            Struct::default(),
            Some(true),
        )),
        // `дальше`, `играй`, `назад`, `продолжи`, `следующий` need the music
        // queue in TS; this port has no music backend, so they are ignored.
        _ => None,
    }
}

fn struct_client_action(name: &str, payload: Struct, is_led_silent: Option<bool>) -> TDirective {
    TDirective {
        r#type: "client_action".to_owned(),
        name: name.to_owned(),
        is_led_silent: is_led_silent.unwrap_or(false),
        payload_type: Some(PayloadType::Payload(payload)),
        ..Default::default()
    }
}

fn raw_client_action<M: Message>(name: &str, payload: &M) -> TDirective {
    TDirective {
        r#type: "client_action".to_owned(),
        name: name.to_owned(),
        is_led_silent: true,
        payload_type: Some(PayloadType::PayloadRaw(payload.encode_to_vec())),
        ..Default::default()
    }
}

fn parse_arguments<T: for<'de> Deserialize<'de>>(call: &DirectiveCall) -> Option<T> {
    match serde_json::from_value(call.arguments.clone()) {
        Ok(arguments) => Some(arguments),
        Err(error) => {
            tracing::warn!(name = %call.name, %error, arguments = %call.arguments, "invalid directive arguments");
            None
        }
    }
}

fn object<const N: usize>(fields: [(&str, ProtoValue); N]) -> Struct {
    Struct {
        fields: fields
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    }
}

fn nested_struct(name: &str, value: Struct) -> Struct {
    object([(
        name,
        ProtoValue {
            kind: Some(Kind::StructValue(value)),
        },
    )])
}

fn string(value: &str) -> ProtoValue {
    ProtoValue {
        kind: Some(Kind::StringValue(value.to_owned())),
    }
}

fn number(value: f64) -> ProtoValue {
    ProtoValue {
        kind: Some(Kind::NumberValue(value)),
    }
}

#[derive(Debug, Deserialize)]
struct IdArgs {
    id: String,
}

#[derive(Debug, Deserialize)]
struct DurationArgs {
    #[serde(rename = "durationSeconds")]
    duration_seconds: i64,
}

#[derive(Debug, Deserialize)]
struct VolumeArgs {
    volume: i64,
}

#[derive(Debug, Deserialize)]
struct BluetoothArgs {
    enable: bool,
}

#[derive(Debug, Deserialize)]
struct IoTSoundArgs {
    #[serde(rename = "isPowerOn")]
    is_power_on: bool,
}

#[derive(Debug, Deserialize)]
struct RewindArgs {
    #[serde(rename = "amountMs")]
    amount_ms: i64,
    direction: String,
}

#[derive(Debug, Deserialize)]
struct AlarmTimeArgs {
    hours: u32,
    minutes: u32,
    seconds: u32,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum AlarmDay {
    Weekday(u32),
    Date { day: u32, month: u32, year: u32 },
}

#[derive(Debug, Deserialize)]
struct AlarmAddArgs {
    days: Vec<AlarmDay>,
    time: AlarmTimeArgs,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, arguments: Value) -> DirectiveCall {
        DirectiveCall {
            name: format!("smart_speaker_{name}"),
            arguments,
        }
    }

    #[test]
    fn advertises_volume_timer_and_home_functions() {
        let functions = prepare_functions();
        // The 18 functions of `BaseDirectiveFunctionProvider` in
        // `src/routers/alice/base-provider.ts` minus the three music functions
        // that `convert` drops: the Rust port has no music backend.
        assert_eq!(functions.as_object().map(Map::len), Some(15));
        for name in [
            "smart_speaker_set_sound_volume",
            "smart_speaker_set_sound_volume_louder",
            "smart_speaker_timer_set",
            "smart_speaker_alarm_add",
            "smart_speaker_player_pause",
            "smart_speaker_player_rewind",
            "smart_speaker_play_iot_sound",
        ] {
            assert!(functions.get(name).is_some(), "missing {name}");
        }
        for name in [
            "smart_speaker_player_play",
            "smart_speaker_player_next_track",
            "smart_speaker_player_previous_track",
        ] {
            assert!(
                functions.get(name).is_none(),
                "{name} is dropped by convert and must not be advertised"
            );
        }
    }

    #[test]
    fn volume_becomes_a_sound_set_level_action() {
        let directive = convert(
            &call("set_sound_volume", json!({"volume": 4})),
            &DirectiveContext::default(),
        )
        .unwrap();
        assert_eq!(directive.r#type, "client_action");
        assert_eq!(directive.name, "sound_set_level");
        assert!(directive.is_led_silent);
        let Some(PayloadType::Payload(payload)) = directive.payload_type else {
            panic!("expected a struct payload");
        };
        assert_eq!(
            payload.fields["new_level"].kind,
            Some(Kind::NumberValue(4.0))
        );
        assert_eq!(
            payload.fields["new_percent_level"].kind,
            Some(Kind::NumberValue(40.0))
        );
    }

    #[test]
    fn louder_and_quieter_keep_the_upstream_names() {
        let louder = convert(
            &call("set_sound_volume_louder", json!({})),
            &DirectiveContext::default(),
        )
        .unwrap();
        assert_eq!(louder.name, "sound_louder");
        let quieter = convert(
            &call("set_sound_volume_quieter", json!({})),
            &DirectiveContext::default(),
        )
        .unwrap();
        assert_eq!(quieter.name, "sound_quiter");
    }

    #[test]
    fn timer_set_carries_the_duration() {
        let directive = convert(
            &call("timer_set", json!({"durationSeconds": 120})),
            &DirectiveContext::default(),
        )
        .unwrap();
        assert_eq!(directive.name, "timer_set_directive");
        let Some(PayloadType::PayloadRaw(raw)) = directive.payload_type else {
            panic!("expected a raw payload");
        };
        let payload = TTimerSetDirective::decode(raw.as_slice()).unwrap();
        let timer = payload.timer.unwrap();
        assert_eq!(timer.duration, 120);
        assert_eq!(timer.remaining, 120);
        assert!(!timer.timer_id.is_empty());
    }

    #[test]
    fn alarm_add_carries_days_and_time() {
        let directive = convert(
            &call(
                "alarm_add",
                json!({"days": [1, {"day": 5, "month": 12, "year": 2026}],
                       "time": {"hours": 7, "minutes": 30, "seconds": 0}}),
            ),
            &DirectiveContext {
                timezone_name: "Europe/Moscow".to_owned(),
                timezone_offset_seconds: 10_800,
            },
        )
        .unwrap();
        assert_eq!(directive.name, "alarm_add_directive");
        let Some(PayloadType::PayloadRaw(raw)) = directive.payload_type else {
            panic!("expected a raw payload");
        };
        let payload = TAlarmAddDirective::decode(raw.as_slice()).unwrap();
        let alarm = payload.alarm.unwrap();
        assert_eq!(alarm.local_time.unwrap().hours, 7);
        assert_eq!(alarm.activation_days.len(), 2);
        assert_eq!(alarm.timezone.unwrap().timezone_name, "Europe/Moscow");
    }

    #[test]
    fn unknown_and_invalid_directives_do_not_panic() {
        assert!(
            convert(
                &call("does_not_exist", json!({})),
                &DirectiveContext::default()
            )
            .is_none()
        );
        assert!(
            convert(
                &call("set_sound_volume", json!({"volume": "loud"})),
                &DirectiveContext::default()
            )
            .is_none()
        );
    }

    #[test]
    fn placeholder_keeps_its_name() {
        let directive = tts_play_placeholder(None);
        assert_eq!(directive.name, "tts_play_placeholder");
        assert_eq!(directive.r#type, "client_action");
    }
}
