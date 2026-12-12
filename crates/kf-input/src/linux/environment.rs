//! What an X session says about the environment a recording is made in
//! (EXPERIMENT_PLAN.md §0.3).

use super::x11::X11RawCapture;
use crate::{Availability, Capture};
use serde_json::{Value, json};
use std::error::Error;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{ConnectionExt as _, ModeFlag, ModeInfo};
use x11rb::protocol::xinput::{ConnectionExt as _, DeviceType, XIGetPropertyItems};
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

type Res<T> = Result<T, Box<dyn Error>>;

/// The refresh rate and the libinput acceleration of the pointer devices (or
/// of X device `only`) in this X session. Only reads; null without an X server
/// (a Wayland session's is Xwayland).
pub fn x11(only: Option<u16>) -> Res<Value> {
    if X11RawCapture::default().info().availability != Availability::Available {
        return Ok(Value::Null);
    }
    let (conn, screen) = RustConnection::connect(None)?;
    let root = conn.setup().roots.get(screen).ok_or("no such screen")?.root;
    Ok(json!({
        "refresh_hz": refresh_hz(&conn, root).ok(),
        "pointer_accel": pointer_accel(&conn, only).ok(),
    }))
}

/// Of the primary output, or of the only active one. Nothing is probed.
fn refresh_hz(conn: &RustConnection, root: u32) -> Res<Option<f64>> {
    conn.randr_query_version(1, 3)?.reply()?;
    let r = conn.randr_get_screen_resources_current(root)?.reply()?;
    let primary = conn.randr_get_output_primary(root)?.reply()?.output;
    let mut active = Vec::new();
    for &c in &r.crtcs {
        let crtc = conn.randr_get_crtc_info(c, r.config_timestamp)?.reply()?;
        if crtc.mode != 0 {
            active.push(crtc);
        }
    }
    let crtc = active.iter().find(|c| c.outputs.contains(&primary));
    let Some(crtc) = crtc.or(active.first().filter(|_| active.len() == 1)) else {
        return Ok(None);
    };
    Ok(r.modes.iter().find(|m| m.id == crtc.mode).and_then(mode_hz))
}

fn mode_hz(m: &ModeInfo) -> Option<f64> {
    let has = |f: ModeFlag| u32::from(m.mode_flags) & u32::from(f) != 0;
    let lines = f64::from(m.vtotal) * if has(ModeFlag::DOUBLE_SCAN) { 2.0 } else { 1.0 };
    let total = f64::from(m.htotal) * lines;
    let fields = if has(ModeFlag::INTERLACE) { 2.0 } else { 1.0 };
    (total > 0.0).then(|| f64::from(m.dot_clock) * fields / total)
}

/// Every different setting among the devices that libinput drives, without
/// the devices.
fn pointer_accel(conn: &RustConnection, only: Option<u16>) -> Res<Vec<Value>> {
    conn.xinput_xi_query_version(2, 2)?.reply()?;
    let atom = |name: &[u8]| -> Res<u32> { Ok(conn.intern_atom(true, name)?.reply()?.atom) };
    let profile = atom(b"libinput Accel Profile Enabled")?;
    let speed = atom(b"libinput Accel Speed")?;
    let get = |device, property| -> Res<XIGetPropertyItems> {
        let c = conn.xinput_xi_get_property(device, false, property, 0u32, 0, 16)?;
        Ok(c.reply()?.items)
    };
    let mut found = Vec::new();
    for i in conn.xinput_xi_query_device(0u16)?.reply()?.infos {
        let pointer = [DeviceType::SLAVE_POINTER, DeviceType::FLOATING_SLAVE];
        let wanted = only.is_none_or(|d| d == i.deviceid);
        // Atom 0: no device has the property.
        if !pointer.contains(&i.type_) || !wanted || profile == 0 || speed == 0 {
            continue;
        }
        let accel = accel(&get(i.deviceid, profile)?, &get(i.deviceid, speed)?);
        found.extend(accel.filter(|a| !found.contains(a)));
    }
    Ok(found)
}

/// Of one device; `None` if libinput does not drive it.
pub(super) fn accel(profile: &XIGetPropertyItems, speed: &XIGetPropertyItems) -> Option<Value> {
    let (XIGetPropertyItems::Data8(on), XIGetPropertyItems::Data32(speed)) = (profile, speed)
    else {
        return None;
    };
    let names = ["adaptive", "flat", "custom"];
    let profile = names.iter().zip(on).find(|(_, on)| **on != 0);
    let profile = profile.map_or("none", |(name, _)| *name);
    let speed = f32::from_bits(*speed.first()?);
    (!on.is_empty()).then(|| json!({"profile": profile, "speed": speed}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_settings_are_read() {
        use XIGetPropertyItems::{Data8, Data32};
        let mut m = ModeInfo {
            dot_clock: 148_500_000,
            htotal: 2200,
            vtotal: 1125,
            ..Default::default()
        };
        assert_eq!(mode_hz(&m), Some(60.0));
        m.mode_flags = ModeFlag::INTERLACE;
        assert_eq!(mode_hz(&m), Some(120.0));
        m.mode_flags = ModeFlag::DOUBLE_SCAN;
        assert_eq!(mode_hz(&m), Some(30.0));
        m.vtotal = 0;
        assert_eq!(mode_hz(&m), None);

        let speed = Data32(vec![(-0.5f32).to_bits()]);
        for (on, want) in [
            (vec![1, 0], "adaptive"),
            (vec![0, 1, 0], "flat"),
            (vec![0, 0, 1], "custom"),
            (vec![0, 0], "none"),
        ] {
            assert_eq!(
                accel(&Data8(on), &speed),
                Some(json!({"profile": want, "speed": -0.5}))
            );
        }
        // No such properties: another driver.
        assert_eq!(accel(&Data8(vec![]), &speed), None);
        assert_eq!(accel(&Data32(vec![]), &speed), None);
        assert_eq!(accel(&Data8(vec![1]), &Data32(vec![])), None);
    }
}
