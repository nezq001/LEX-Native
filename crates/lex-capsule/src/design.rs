use std::rc::Rc;

use slint::platform::{
    software_renderer::MinimalSoftwareWindow, Platform, PlatformError, WindowAdapter,
};

pub const WIDTH: u32 = 144;
pub const HEIGHT: u32 = 46;

pub struct CapsulePlatform(pub Rc<MinimalSoftwareWindow>);

impl Platform for CapsulePlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

slint::slint! {
    import "assets/fonts/Nunito-Regular.ttf";
    import "assets/fonts/Nunito-SemiBold.ttf";
    import "assets/fonts/Nunito-Bold.ttf";
    export component Capsule inherits Window {
        background: transparent;
        in property <length> lid: 11px;
        in property <length> gaze: 0px;
        in property <bool> reduced-motion: false;
        property <length> animated-gaze: gaze;
        animate animated-gaze { duration: root.reduced-motion ? 0ms : 140ms; easing: ease-in-out; }

        Rectangle {
            width: parent.width;
            height: parent.height;
            border-radius: 18px;
            background: black;
        }
        Rectangle {
            width: parent.width;
            height: 19px;
            background: black;
        }

        Rectangle {
            width: 20px;
            height: 1px;
            x: (parent.width - self.width) / 2 + root.animated-gaze;
            y: 21px;
            background: #fff9;
        }
        for offset in [-14px, 14px]: Rectangle {
            width: 11px;
            height: root.lid;
            x: (parent.width - self.width) / 2 + offset + root.animated-gaze;
            y: 21.5px - self.height / 2;
            border-radius: 6px;
            background: white;
            animate height { duration: root.reduced-motion ? 0ms : 85ms; easing: ease-in-out; }
        }
    }

    component ProcessMark inherits Rectangle {
        in property <int> phase;
        in property <string> type-family;
        in property <int> type-weight;
        in property <length> type-size;
        width: 12px;
        height: 12px;

        if root.phase == 6 || root.phase == 7 || root.phase == 8: Text {
            width: 100%; height: 100%;
            text: root.phase == 6 ? "✓" : root.phase == 7 ? "!" : "–";
            font-family: root.type-family; font-size: root.type-size; font-weight: root.type-weight;
            color: #dedede;
            horizontal-alignment: center; vertical-alignment: center;
        }
    }

    export component ProductionCapsule inherits Window {
        in property <string> type-family;
        in property <int> type-regular;
        in property <int> type-semibold;
        in property <int> type-bold;
        in property <length> type-body;
        in property <length> type-caption;
        in property <length> type-status;
        in property <length> type-control;
        default-font-family: root.type-family;
        default-font-size: root.type-body;
        background: transparent;
        in property <length> face-y: 12px;
        in property <float> face-open;
        in property <length> gaze-x;
        in property <length> gaze-y;
        in property <float> eye-height: 1;
        in property <float> face-opacity: 1;
        in property <float> display-opacity: 1;
        in property <float> status-opacity: 0;
        in property <float> caption-opacity: 0;
        in property <float> audio: 0;
        in property <bool> listening;
        in property <float> music-indicator: 0;
        in property <float> band-a;
        in property <float> band-b;
        in property <float> band-c;
        in property <float> band-d;
        in property <float> band-e;
        in property <float> progress: 0;
        in property <float> progress-opacity: 0;
        in property <length> music-x: 0px;
        in property <length> music-y: 0px;
        in property <int> phase: 0;
        in property <bool> reduced-motion;
        in property <string> status-text;
        in property <string> transcript-text;
        in property <float> transcript-opacity;
        in property <length> transcript-height;
        in property <bool> correction-active;
        in property <string> correction-prefix;
        in property <string> correction-before;
        in property <string> correction-after;
        in property <string> correction-suffix;
        in property <length> correction-drop;
        in property <length> correction-land;
        in property <float> correction-old-opacity;
        in property <float> correction-new-opacity;
        in property <string> answer-text;
        in property <string> entering-word;
        out property <length> entering-width: word-measure.preferred-width;
        out property <length> entering-height: word-measure.preferred-height;
        word-measure := Text {
            visible: false; text: root.entering-word;
            font-size: root.type-body; font-weight: root.type-regular;
        }
        in property <bool> answer-visible;
        in property <length> answer-width: 64px;
        in property <length> answer-height: 40px;
        in property <length> answer-scroll;
        out property <length> answer-content-height: answer-label.preferred-height + 14px;
        in property <float> answer-opacity;
        in property <float> playback;
        in property <bool> speaking;
        in property <float> scan-opacity;
        in property <float> thinking: -1;
        in property <int> notice-phase;
        in property <length> status-width;
        in property <length> status-y;
        in property <length> transcript-y;
        in property <length> notice-y;
        in property <bool> cards-fit;
        in property <string> notice-text;
        in property <int> highlighted-control: -1;
        in property <int> pressed-control: -1;
        in property <int> focused-control: -1;
        in property <string> control-hint;
        in property <bool> show-cancel;
        in property <float> cancel-opacity;
        in property <length> cancel-x;
        in property <length> cancel-y;
        in property <length> cancel-size;
        in property <bool> show-modes;
        for i in 5: Rectangle {
            x: root.cx + (i < 4 ? -40px + i * 20px : root.cancel-x);
            y: i < 4 ? root.status-y + 8px : root.cancel-y;
            width: i < 4 ? 20px : root.cancel-size;
            height: i < 4 ? 16px : root.cancel-size;
            border-radius: 5px;
            opacity: root.control-opacity * (i < 4 ? (root.show-modes ? 1 : 0) : root.cancel-opacity);
            Rectangle {
                width: root.pressed-control == i && !root.reduced-motion ? 17px : 19px;
                height: root.pressed-control == i && !root.reduced-motion ? 13px : 15px;
                x: (parent.width - self.width) / 2;
                y: (parent.height - self.height) / 2;
                border-radius: 5px;
                background: root.pressed-control == i ? #555555 : root.highlighted-control == i ? #3b3b3b : #00000000;
                animate width, height, background {
                    duration: root.reduced-motion ? 0ms : root.pressed-control == i ? 90ms : root.highlighted-control == i ? 120ms : 180ms;
                    easing: ease-in-out;
                }
            }
            Rectangle {
                x: 1px; y: 1px; width: parent.width - 2px; height: parent.height - 2px;
                border-radius: 5px;
                border-width: root.focused-control == i ? 1.5px : 0px;
                border-color: #dedede;
                background: transparent;
            }
            if i < 4 && i != 1: Text {
                text: i == 0 ? "↖" : i == 2 ? "✎" : "···";
                font-size: root.type-control; font-weight: root.type-semibold; color: root.pressed-control == i || root.highlighted-control == i ? #f4f4f4 : #a0a0a0;
                animate color { duration: root.reduced-motion ? 0ms : 120ms; }
                horizontal-alignment: center; vertical-alignment: center;
            }
            if i == 1: Path {
                x: 5px; y: 3px; width: 10px; height: 10px;
                viewbox-width: 10; viewbox-height: 10;
                stroke: root.pressed-control == i || root.highlighted-control == i ? #f4f4f4 : #a0a0a0;
                stroke-width: 1px;
                animate stroke { duration: root.reduced-motion ? 0ms : 120ms; }
                commands: "M 5 0.8 Q 3.5 0.8 3.5 2.3 L 3.5 4.4 Q 3.5 5.9 5 5.9 Q 6.5 5.9 6.5 4.4 L 6.5 2.3 Q 6.5 0.8 5 0.8 Z M 2 4.3 L 2 4.6 Q 2 7.4 5 7.4 Q 8 7.4 8 4.6 L 8 4.3 M 5 7.4 L 5 9 M 3.5 9 L 6.5 9";
            }
            if i == 4: Text {
                y: 4px; height: parent.height;
                text: "×";
                font-size: root.type-status; font-weight: root.type-semibold;
                color: root.pressed-control == i || root.highlighted-control == i ? #f4f4f4 : #bcbcbc;
                horizontal-alignment: center; vertical-alignment: center;
            }
        }
        property <length> cx: root.width / 2;
        if root.control-hint != "": Rectangle {
            x: root.cx - self.width / 2;
            y: root.status-y - (root.show-modes ? 4px : 13px);
            width: 116px; height: 13px;
            background: #2b2b2b;
            border-radius: 4px;
            opacity: root.control-opacity;
            Text {
                text: root.control-hint;
                color: #f4f4f4;
                font-size: root.type-control; font-weight: root.type-regular;
                horizontal-alignment: center;
                vertical-alignment: center;
            }
        }
        Rectangle {
            x: root.cx - 41px;
            y: root.status-y + 6px + (root.reduced-motion ? 0px : (1 - root.caption-opacity) * 2px);
            width: max(0px, root.cx + root.cancel-x - self.x - 3px);
            height: 16px;
            clip: true;
            opacity: root.notice-text == "" ? root.status-opacity * root.caption-opacity * root.display-opacity : 0;
            Text {
                text: root.status-text; overflow: elide;
                width: parent.width; height: parent.height;
                font-size: root.type-status; font-weight: root.type-semibold; color: #e1e1e1;
                vertical-alignment: center;
            }
        }
        if root.cards-fit && root.notice-text != "": Rectangle {
            x: root.cx - 178px; y: root.notice-y;
            opacity: root.display-opacity;
            width: 356px; height: 32px;
            border-radius: 10px;
            background: #1b1b1b;
            border-color: #404040;
            border-width: 1px;
            ProcessMark { x: 10px; y: 10px; phase: root.notice-phase; type-family: root.type-family; type-weight: root.type-bold; type-size: root.type-status; }
            Text {
                x: root.notice-phase > 0 ? 26px : 12px; width: parent.width - self.x - 12px;
                height: parent.height;
                text: root.notice-text;
                font-size: root.type-caption; font-weight: root.type-regular; vertical-alignment: center;
                wrap: word-wrap; overflow: elide; color: #f2f2f2;
            }
        }
        Rectangle {
            x: root.cx - 178px; y: root.transcript-y;
            width: 356px; height: root.transcript-height;
            border-radius: 12px; clip: true;
            visible: root.cards-fit && root.transcript-opacity > 0;
            opacity: root.transcript-opacity * root.display-opacity;
            background: #1b1b1b;
            border-color: #404040;
            border-width: 1px;
            if !root.correction-active: Text {
                x: 13px; y: 6px; width: parent.width - 26px; height: max(0px, parent.height - 10px);
                text: root.transcript-text; font-size: root.type-body; font-weight: root.type-regular;
                wrap: word-wrap; overflow: elide; color: #f2f2f2;
            }
            if root.correction-active && root.correction-prefix == "" && root.correction-suffix == "": Rectangle {
                x: 13px; y: 6px; width: parent.width - 26px; height: max(0px, parent.height - 10px);
                Text {
                    y: root.correction-drop; height: parent.height;
                    text: root.correction-before; font-size: root.type-body; font-weight: root.type-regular; wrap: word-wrap; overflow: elide; color: #f2f2f2;
                    opacity: root.correction-old-opacity;
                }
                Text {
                    y: root.correction-land; height: parent.height;
                    text: root.correction-after; font-size: root.type-body; font-weight: root.type-regular; wrap: word-wrap; overflow: elide; color: #f2f2f2;
                    opacity: root.correction-new-opacity;
                }
            }
            if root.correction-active && (root.correction-prefix != "" || root.correction-suffix != ""): HorizontalLayout {
                x: 13px; y: 6px; width: parent.width - 26px; height: max(0px, parent.height - 10px);
                alignment: start;
                Text { horizontal-stretch: 0; text: root.correction-prefix; font-size: root.type-body; font-weight: root.type-regular; color: #f2f2f2; }
                Rectangle {
                    horizontal-stretch: 0;
                    min-width: changed.preferred-width * root.correction-new-opacity + outgoing.preferred-width * (1 - root.correction-new-opacity);
                    outgoing := Text {
                        y: root.correction-drop; text: root.correction-before; font-size: root.type-body; font-weight: root.type-regular;
                        color: #f2f2f2; opacity: root.correction-old-opacity;
                    }
                    changed := Text {
                        y: root.correction-land; text: root.correction-after; font-size: root.type-body; font-weight: root.type-regular;
                        color: #f2f2f2; opacity: root.correction-new-opacity;
                    }
                }
                Text { horizontal-stretch: 0; text: root.correction-suffix; font-size: root.type-body; font-weight: root.type-regular; color: #f2f2f2; }
            }
        }
        Rectangle {
            visible: root.cards-fit && root.answer-visible;
            x: root.cx - root.answer-width / 2; y: root.transcript-y;
            opacity: root.display-opacity;
            width: root.answer-width; height: root.answer-height;
            border-radius: 12px; clip: true;
            background: #1b1b1b;
            border-color: #404040;
            border-width: 1px;
            Rectangle {
                x: 13px; y: 7px; width: 330px; height: max(0px, parent.height - 14px); clip: true;
                answer-label := Text {
                    y: -root.answer-scroll; width: parent.width;
                    text: root.answer-text; opacity: root.answer-opacity;
                    font-size: root.type-body; font-weight: root.type-regular; wrap: word-wrap; color: #f2f2f2;
                }
            }
            if root.answer-content-height > parent.height + 1px: Rectangle {
                x: parent.width - 7px;
                width: 3px; height: max(12px, (parent.height - 18px) * parent.height / root.answer-content-height);
                y: 9px + (parent.height - 18px - self.height) * root.answer-scroll / max(1px, root.answer-content-height - parent.height);
                background: #999999; border-radius: 1.5px;
            }
        }
        in property <float> control-opacity: 0;
        property <length> face-center-x: root.cx + root.gaze-x;
        property <length> face-center-y: root.face-y + root.gaze-y;
        in property <length> idle-eye-width;
        in property <length> idle-eye-height;
        in property <length> idle-eye-offset;
        property <length> eye-width: root.idle-eye-width + 3.5px * root.face-open;
        property <length> eye-core-height: (root.idle-eye-height + 0.6px * root.face-open) * root.eye-height;
        property <length> eye-spacing: root.idle-eye-offset + 3.2px * root.face-open;

        // The core and its faint halo share the exact center of both eyes.
        if root.scan-opacity > 0: Rectangle {
            width: 2 * (root.eye-spacing + root.eye-width / 2 + 27px);
            height: 3.4px;
            x: root.face-center-x - self.width / 2;
            y: root.face-center-y - self.height / 2;
            opacity: root.face-opacity * root.scan-opacity;
            for segment in 49: Rectangle {
                property <float> offset: abs(segment - 24) / 24.0;
                property <float> tail: clamp((1 - self.offset) / 0.49, 0, 1);
                property <float> intensity: pow(self.tail, 1.65);
                x: parent.width * segment / 49;
                width: parent.width * (segment + 1) / 49 - self.x;
                height: parent.height;
                background: #ffffff24;
                opacity: self.intensity;
                Rectangle {
                    y: (parent.height - self.height) / 2;
                    width: parent.width;
                    height: 1.5px;
                    background: #ffffffda;
                }
            }
        }

        for sign in [-1, 1]: Rectangle {
            x: root.face-center-x + sign * root.eye-spacing - self.width / 2;
            y: root.face-center-y - self.height / 2;
            width: root.eye-width;
            height: root.eye-core-height;
            opacity: root.face-opacity;
            for step in 6: Rectangle {
                property <length> spread: (6 - step) * 1.02px;
                x: -self.spread;
                y: -self.spread;
                width: parent.width + self.spread * 2;
                height: parent.height + self.spread * 2;
                border-radius: self.height / 2;
                background: #fff;
                opacity: (0.007 + (step + 1) * (step + 1) * 0.00185) * root.eye-height;
            }
            Rectangle {
                width: parent.width;
                height: parent.height;
                border-radius: self.height / 2;
                background: #fff;
            }
        }

        if root.speaking && root.playback > 0: Rectangle {
            width: parent.width;
            height: parent.height;
            for i in 27: Rectangle {
                property <float> strength: root.reduced-motion ? 0.45 : root.playback;
                property <float> taper: 1 - abs(i - 13) / 14.0;
                width: 1.1px;
                height: 1px + 13px * self.taper * self.taper * self.strength;
                x: root.face-center-x + (i - 13) * 2.45px - self.width / 2;
                y: root.face-center-y + 11px - self.height / 2;
                border-radius: self.width / 2;
                opacity: root.face-opacity * (0.25 + 0.75 * self.taper);
                background: #f4f4f4;
            }
        }

        if root.listening: Rectangle {
            width: parent.width;
            height: parent.height;
            for sign in [-1, 1]: Rectangle {
                width: parent.width;
                height: parent.height;
                for bar in 4: Rectangle {
                    width: 1.15px;
                    height: 1.5px + (bar == 1 ? 19px : bar == 3 ? 7px : 12px) * root.audio;
                    x: root.face-center-x + sign * (41px + bar * 3.5px) - self.width / 2;
                    y: root.face-center-y - self.height / 2;
                    border-radius: self.width / 2;
                    opacity: root.face-opacity * (0.24 + 0.76 * root.audio);
                    background: #f4f4f4;
                }
            }
        }

        Rectangle {
            x: root.cx - 86px; y: 53px; width: 172px; height: 3px;
            border-radius: 1.5px; opacity: root.progress-opacity; background: #414141;
            Rectangle { width: max(1px, parent.width * root.progress); height: parent.height; border-radius: 1.5px; background: #cecece; }
        }

        for band[index] in [root.band-a, root.band-b, root.band-c, root.band-d, root.band-e]: Rectangle {
            width: 2px;
            height: 2px + 10px * band;
            x: root.cx + root.music-x + (index - 2) * 3px;
            y: root.music-y - self.height / 2;
            border-radius: 1px;
            background: #bfbfbf;
            opacity: root.music-indicator;
        }
    }
}
