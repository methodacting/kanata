#![cfg(all(
    windows,
    feature = "vimputer_control",
    feature = "simulated_output",
    not(any(feature = "simulated_input", feature = "interception_driver")),
))]

use kanata_state_machine::oskbd::{InputEvent, KeyEvent, KeyValue};
use kanata_state_machine::{Kanata, OsCode};

fn output(config: &str, modifier: OsCode, use_shortcut: bool) -> Vec<String> {
    let mut kanata = Kanata::new_from_str(config, Default::default()).unwrap();
    let mut events = vec![(modifier, KeyValue::Press)];
    if use_shortcut {
        events.extend([
            (OsCode::KEY_SLASH, KeyValue::Press),
            (OsCode::KEY_SLASH, KeyValue::Release),
        ]);
    }
    events.push((modifier, KeyValue::Release));
    for (key, value) in events {
        kanata
            .handle_input_event(&KeyEvent::new(key, value))
            .unwrap();
        kanata.tick_ms(20, &None).unwrap();
    }
    kanata
        .kbd_out
        .outputs
        .events
        .into_iter()
        .filter(|line| !line.starts_with("t:"))
        .collect()
}

#[test]
fn consumed_win_and_alt_chords_mask_both_modifier_taps() {
    for (key, name) in [
        (OsCode::KEY_LEFTMETA, "lmet"),
        (OsCode::KEY_RIGHTMETA, "rmet"),
        (OsCode::KEY_LEFTALT, "lalt"),
        (OsCode::KEY_RIGHTALT, "ralt"),
    ] {
        let config = format!(
            "(defcfg process-unmapped-keys yes)\n(defsrc /)\n\
             (deflayer base (multi (suppress-keys {name}) (push-msg hud-action)))"
        );
        let down = format!(
            "out:{}",
            InputEvent::from(KeyEvent::new(key, KeyValue::Press))
        );
        let up = format!(
            "out:{}",
            InputEvent::from(KeyEvent::new(key, KeyValue::Release))
        );
        assert_eq!(output(&config, key, false), [down.clone(), up.clone()]);
        assert_eq!(
            output(&config, key, true),
            [
                down.as_str(),
                "out-code:232;Press",
                "out-code:232;Release",
                up.as_str(),
                down.as_str(),
                "out-code:232;Press",
                "out-code:232;Release",
                up.as_str(),
            ],
        );
    }
}
