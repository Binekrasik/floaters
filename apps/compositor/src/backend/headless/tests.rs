use crate::backend::headless::input_socket::InputMessage;

#[test]
fn input_message_parses_motion_and_probe_commands() {
    let motion: InputMessage =
        serde_json::from_str(r#"{"type":"motion","x":2000.5,"y":120.0,"sent_ns":42}"#).unwrap();
    assert!(matches!(
        motion,
        InputMessage::Motion {
            x,
            y,
            sent_ns: Some(42)
        } if (x - 2000.5).abs() < f64::EPSILON && (y - 120.0).abs() < f64::EPSILON
    ));
    let probe: InputMessage =
        serde_json::from_str(r#"{"type":"pixel_probe","output":"Headless-2","x":40,"y":80}"#)
            .unwrap();
    assert!(matches!(
        probe,
        InputMessage::PixelProbe {
            ref output,
            x: 40,
            y: 80
        } if output == "Headless-2"
    ));
}
