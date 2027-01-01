//! Compare the live Swift implementation used by both Apple apps, including
//! rectangle order, transparent shades and each component of the Metal arc.
#![cfg(target_os = "macos")]

use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::process::{Command, Stdio};
use thurm_render::box_drawing::{is_procedural, rects};

#[test]
fn matches_swift_box_drawing() {
    // Tiny cells exercise clipping and empty dashes. Include both scales of
    // the Mac reference frames, odd/even centers, wide cells and large inputs.
    let sizes = [
        (1, 1),
        (1, 9),
        (7, 1),
        (2, 3),
        (5, 5),
        (8, 17),
        (9, 16),
        (10, 20),
        (11, 21),
        (17, 33),
        (24, 12),
        (32, 64),
        (u16::MAX, u16::MAX),
    ];
    let mut input = String::from(include_str!(
        "../../../macos/Sources/Thurm/BoxDrawing.swift"
    ));
    input.push_str(r#"
func dumpCell(_ w: Int, _ h: Int, _ t: Int) {
    for ch in UInt32(0x24ff)...UInt32(0x25a0) {
        var line = BoxDrawing.isProcedural(ch) ? "1" : "0"
        for b in BoxDrawing.rects(for: ch, width: w, height: h, light: t) {
            line += " \(b.x) \(b.y) \(b.w) \(b.h) \(b.alpha.bitPattern)"
            if let a = b.arc {
                line += " arc \(a.x.bitPattern) \(a.y.bitPattern) \(a.z.bitPattern) \(a.w.bitPattern)"
            }
        }
        print(line)
    }
}
"#);
    let mut cases = Vec::new();
    for (w, h) in sizes {
        for light in [0, 1, 2, 3, 5, u16::MAX] {
            writeln!(input, "dumpCell({w}, {h}, {light})").unwrap();
            cases.push((w, h, light));
        }
    }
    let mut swift = Command::new("swift")
        .arg("-DDEBUG")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("Swift toolchain required for Apple renderer parity");
    swift
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    const MAX_OUTPUT: usize = 4 * 1024 * 1024;
    let mut output = Vec::new();
    let read = swift
        .stdout
        .take()
        .unwrap()
        .take(MAX_OUTPUT as u64 + 1)
        .read_to_end(&mut output);
    if read.is_err() || output.len() > MAX_OUTPUT {
        let _ = swift.kill();
    }
    let status = swift.wait().unwrap();
    read.unwrap();
    assert!(output.len() <= MAX_OUTPUT, "Swift output exceeded 4 MiB");
    assert!(status.success(), "Swift exited with {status}");
    let mut lines = std::str::from_utf8(&output).unwrap().lines();
    for (w, h, light) in cases {
        for ch in 0x24ff..=0x25a0 {
            let mut actual = u8::from(is_procedural(ch)).to_string();
            for b in rects(ch, w, h, light) {
                write!(
                    actual,
                    " {} {} {} {} {}",
                    b.x,
                    b.y,
                    b.w,
                    b.h,
                    b.alpha.to_bits()
                )
                .unwrap();
                if let Some(arc) = b.arc {
                    actual.push_str(" arc");
                    for component in arc {
                        write!(actual, " {}", component.to_bits()).unwrap();
                    }
                }
            }
            assert_eq!(
                actual,
                lines.next().unwrap(),
                "U+{ch:04X}, {w}x{h}, light={light}"
            );
        }
    }
    assert!(lines.next().is_none());
}
