//! Small painted tray icon, so the indicator is visible even when the
//! desktop theme lacks a matching symbolic icon.

use crate::tray::TrayState;

const SIZE: i32 = 32;

pub fn pixmap(state: TrayState) -> ksni::Icon {
    let mut data = vec![0u8; (SIZE * SIZE * 4) as usize];
    let outline = (0x1b, 0x20, 0x2a, 0xff);
    let face = (0xf7, 0xf9, 0xfc, 0xff);
    let screen = (0x33, 0x40, 0x52, 0xff);

    // Monitor body with a dark outline, readable on light and dark panels.
    rounded_rect(&mut data, 3, 6, 29, 23, 4, outline);
    rounded_rect(&mut data, 4, 7, 28, 22, 3, face);
    rounded_rect(&mut data, 7, 10, 25, 20, 1, screen);

    // Stand.
    rect(&mut data, 15, 22, 17, 25, outline);
    rounded_rect(&mut data, 10, 25, 22, 28, 1, outline);
    rounded_rect(&mut data, 11, 25, 21, 27, 1, face);

    let dot = match state {
        TrayState::Idle => (0x2f, 0x9e, 0x6b, 0xff),
        TrayState::Casting => (0x3b, 0x6f, 0xd4, 0xff),
        TrayState::Error => (0xc2, 0x45, 0x45, 0xff),
        TrayState::Connecting => (0x88, 0x92, 0xa4, 0xff),
    };
    circle(&mut data, 24, 23, 7, (0x1b, 0x20, 0x2a, 0xff));
    circle(&mut data, 24, 23, 5, dot);

    ksni::Icon {
        width: SIZE,
        height: SIZE,
        data,
    }
}

fn put(data: &mut [u8], x: i32, y: i32, color: (u8, u8, u8, u8)) {
    if !(0..SIZE).contains(&x) || !(0..SIZE).contains(&y) {
        return;
    }
    let i = ((y * SIZE + x) * 4) as usize;
    data[i] = color.3;
    data[i + 1] = color.0;
    data[i + 2] = color.1;
    data[i + 3] = color.2;
}

fn rect(data: &mut [u8], x0: i32, y0: i32, x1: i32, y1: i32, color: (u8, u8, u8, u8)) {
    for y in y0..y1 {
        for x in x0..x1 {
            put(data, x, y, color);
        }
    }
}

fn rounded_rect(
    data: &mut [u8],
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    radius: i32,
    color: (u8, u8, u8, u8),
) {
    for y in y0..y1 {
        for x in x0..x1 {
            if in_rounded(x, y, x0, y0, x1, y1, radius) {
                put(data, x, y, color);
            }
        }
    }
}

fn in_rounded(x: i32, y: i32, x0: i32, y0: i32, x1: i32, y1: i32, radius: i32) -> bool {
    let left = (x0 + radius).min(x1 - 1);
    let right = (x1 - 1 - radius).max(left);
    let top = (y0 + radius).min(y1 - 1);
    let bottom = (y1 - 1 - radius).max(top);
    let cx = x.clamp(left, right);
    let cy = y.clamp(top, bottom);
    let dx = x - cx;
    let dy = y - cy;
    dx * dx + dy * dy <= radius * radius
}

fn circle(data: &mut [u8], cx: i32, cy: i32, radius: i32, color: (u8, u8, u8, u8)) {
    for y in cy - radius..=cy + radius {
        for x in cx - radius..=cx + radius {
            let dx = x - cx;
            let dy = y - cy;
            if dx * dx + dy * dy <= radius * radius {
                put(data, x, y, color);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_state_paints_a_complete_icon() {
        for state in [
            TrayState::Connecting,
            TrayState::Idle,
            TrayState::Casting,
            TrayState::Error,
        ] {
            let icon = pixmap(state);
            assert_eq!(icon.width, SIZE);
            assert_eq!(icon.height, SIZE);
            assert_eq!(icon.data.len(), (SIZE * SIZE * 4) as usize);
            assert!(icon.data.chunks_exact(4).any(|pixel| pixel[0] > 0));
        }
    }
}
