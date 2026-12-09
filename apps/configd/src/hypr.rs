//! Hyprland 0.57.2 socket1/Lua IPC, display trials, and keyboard layout trials.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    env,
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    time::Duration,
};

struct Compositor(PathBuf);

impl Compositor {
    fn open() -> Result<Self> {
        let runtime =
            env::var_os("XDG_RUNTIME_DIR").context("The desktop runtime is unavailable")?;
        let instance =
            env::var("HYPRLAND_INSTANCE_SIGNATURE").context("There is no Hyprland session")?;
        Ok(Self(
            PathBuf::from(runtime)
                .join("hypr")
                .join(instance)
                .join(".socket.sock"),
        ))
    }

    fn request(&self, request: &str) -> Result<String> {
        let mut socket = UnixStream::connect(&self.0).context("Could not connect to Hyprland")?;
        let timeout = Some(Duration::from_millis(500));
        socket.set_read_timeout(timeout)?;
        socket.set_write_timeout(timeout)?;
        socket.write_all(request.as_bytes())?;
        let mut reply = String::new();
        socket.take(65536).read_to_string(&mut reply)?;
        Ok(reply)
    }

    fn apply(&self, snippet: &str) -> Result<()> {
        let reply = self.request(&format!("/eval {snippet}"))?;
        ensure!(
            reply.trim() == "ok",
            "Hyprland could not apply the setting: {reply}"
        );
        Ok(())
    }
}

pub fn query(cmd: &str) -> Result<String> {
    Compositor::open()?.request(cmd)
}

pub fn lua_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

pub fn compositor_status(query: &str) -> Result<Value> {
    Ok(serde_json::from_str(&Compositor::open()?.request(query)?)?)
}

pub fn compositor_apply(snippet: &str) -> Result<()> {
    Compositor::open()?.apply(snippet)
}

pub fn get_option(option: &str) -> Result<Value> {
    compositor_status(&format!("j/getoption {option}"))
}

pub fn set_option_lua(option: &str, literal: &str) -> Result<()> {
    compositor_apply(&format!("hl.config({{ [{0}] = {literal} }})", lua_quote(option)))
}

pub fn monitors() -> Result<Value> {
    compositor_status("j/monitors all")
}

fn monitor(name: &str) -> Result<Value> {
    ensure!(
        !name.is_empty()
            && name.len() <= 80
            && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'),
        "Unsupported display connector"
    );
    monitors()?
        .as_array()
        .context("Hyprland did not return connected displays")?
        .iter()
        .find(|item| item["name"] == name && item["disabled"] != true)
        .cloned()
        .context("The display is unavailable")
}

fn identity(item: &Value) -> Value {
    json!([
        item["name"],
        item["make"],
        item["model"],
        item["serial"],
        item["description"]
    ])
}

fn mode(item: &Value) -> Result<String> {
    let mut width = item["width"].as_u64().context("Display mode unavailable")?;
    let mut height = item["height"]
        .as_u64()
        .context("Display mode unavailable")?;
    if !item["transform"].as_u64().unwrap_or(0).is_multiple_of(2) {
        std::mem::swap(&mut width, &mut height);
    }
    let rate = item["refreshRate"]
        .as_f64()
        .context("Refresh rate unavailable")?;
    Ok(format!("{width}x{height}@{rate:.3}Hz"))
}

fn parse_mode_parts(value: &str) -> Result<(u16, u16, f64)> {
    let value = value.strip_suffix("Hz").unwrap_or(value);
    let (size, rate) = value.split_once('@').context("Invalid display mode")?;
    let (w, h) = size.split_once('x').context("Invalid display resolution")?;
    let width = w.parse::<u16>().context("Invalid display width")?;
    let height = h.parse::<u16>().context("Invalid display height")?;
    let hz = rate.parse::<f64>().context("Invalid display refresh rate")?;
    ensure!(hz.is_finite() && hz > 0.0, "Invalid display mode");
    ensure!(
        value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || b"x@.".contains(&byte)),
        "Invalid display mode"
    );
    Ok((width, height, hz))
}

pub fn native_mode(value: &str) -> Result<&str> {
    parse_mode_parts(value)?;
    Ok(value.strip_suffix("Hz").unwrap_or(value))
}

fn modes_match(actual: &str, wanted: &str) -> Result<bool> {
    let (aw, ah, ar) = parse_mode_parts(actual)?;
    let (ww, wh, wr) = parse_mode_parts(wanted)?;
    Ok(aw == ww && ah == wh && (ar - wr).abs() <= 0.1)
}

pub fn display_rule(name: &str, x: i64, y: i64, selected: &str, scale: f64, transform: u32) -> Result<String> {
    Ok(format!(
        "hl.monitor({{ output = {}, mode = {}, position = \"{x}x{y}\", scale = \"{scale}\", transform = {transform} }})",
        lua_quote(name),
        lua_quote(native_mode(selected)?)
    ))
}

fn rule(item: &Value, selected: &str, scale: f64, transform: u32) -> Result<String> {
    let name = item["name"]
        .as_str()
        .context("Display connector unavailable")?;
    let x = item["x"].as_i64().context("Display position unavailable")?;
    let y = item["y"].as_i64().context("Display position unavailable")?;
    display_rule(name, x, y, selected, scale, transform)
}

pub struct DisplayTrial {
    pub ticket: u64,
    name: String,
    display: Value,
    mode: String,
}

pub fn begin_display_trial(
    name: &str,
    selected: &str,
    scale: f64,
    transform: u32,
    ticket: u64,
) -> Result<DisplayTrial> {
    ensure!(
        [0.75, 1.0, 1.25, 1.5, 1.6, 1.75, 2.0, 2.25, 2.5, 3.0].contains(&scale) && transform <= 7,
        "Unsupported display scale or rotation"
    );
    let item = monitor(name)?;
    let old_mode = mode(&item)?;
    let selected = if selected.is_empty() {
        old_mode.as_str()
    } else {
        ensure!(
            item["availableModes"]
                .as_array()
                .is_some_and(|options| options.iter().any(|option| option == selected)),
            "This mode is unavailable on the display"
        );
        selected
    };
    let undo = rule(
        &item,
        &old_mode,
        item["scale"]
            .as_f64()
            .context("Display scale unavailable")?,
        item["transform"].as_u64().unwrap_or(0) as u32,
    )?;
    let script = rule(&item, selected, scale, transform)?;
    compositor_apply(&format!(
        "if nyx_display_trial then error('A display test is already active') end; local revert=function() {undo}; nyx_display_trial=nil end; nyx_display_trial={{ticket={ticket},revert=revert,timer=hl.timer(revert,{{timeout=15000,type='oneshot'}})}}; {script}"
    ))?;
    Ok(DisplayTrial {
        ticket,
        name: name.into(),
        display: identity(&item),
        mode: selected.into(),
    })
}

pub fn finish_display_trial(trial: DisplayTrial, keep: bool) -> Result<()> {
    let token = trial.ticket;
    let restore = format!(
        "if not nyx_display_trial or nyx_display_trial.ticket~={token} then error('Display trial expired') end; nyx_display_trial.timer:set_enabled(false); nyx_display_trial.revert()"
    );
    if !keep {
        return compositor_apply(&restore);
    }
    let item = monitor(&trial.name)?;
    ensure!(
        identity(&item) == trial.display,
        "The connected display changed during the test"
    );
    let actual_mode = mode(&item)?;
    ensure!(
        modes_match(&actual_mode, &trial.mode)?,
        "The display mode did not take effect"
    );
    compositor_apply(&format!(
        "if not nyx_display_trial or nyx_display_trial.ticket~={token} then error('Display trial expired') end; nyx_display_trial.timer:set_enabled(false); nyx_display_trial=nil"
    ))
}

pub fn test_keyboard_layouts(layouts: &[String], active: usize, ticket: u64) -> Result<()> {
    ensure!(!layouts.is_empty() && layouts.len() <= 8, "Supply 1 to 8 keyboard layouts");
    for l in layouts {
        ensure!(
            !l.is_empty() && l.len() <= 32 && l.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
            "Invalid keyboard layout: {l}"
        );
    }
    ensure!(active < layouts.len(), "Active keyboard layout index out of range");
    let joined = layouts.join(",");
    let old = get_option("input:kb_layout")
        .ok()
        .and_then(|v| v["str"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "us".into());
    compositor_apply(&format!(
        "if nyx_layout_trial then error('A keyboard layout test is already active') end; local revert=function() hl.config({{ [\"input:kb_layout\"] = {} }}); nyx_layout_trial=nil end; nyx_layout_trial={{ticket={ticket},revert=revert,timer=hl.timer(revert,{{timeout=15000,type='oneshot'}})}}; hl.config({{ [\"input:kb_layout\"] = {} }})",
        lua_quote(&old),
        lua_quote(&joined)
    ))?;
    let _ = activate_keyboard_layout(active);
    Ok(())
}

pub fn finish_keyboard_layouts(ticket: u64, keep: bool) -> Result<()> {
    if !keep {
        return compositor_apply(&format!(
            "if not nyx_layout_trial or nyx_layout_trial.ticket~={ticket} then error('Keyboard layout trial expired') end; nyx_layout_trial.timer:set_enabled(false); nyx_layout_trial.revert()"
        ));
    }
    compositor_apply(&format!(
        "if not nyx_layout_trial or nyx_layout_trial.ticket~={ticket} then error('Keyboard layout trial expired') end; nyx_layout_trial.timer:set_enabled(false); nyx_layout_trial=nil"
    ))
}

pub fn activate_keyboard_layout(index: usize) -> Result<()> {
    let reply = Compositor::open()?.request(&format!("switchxkblayout all {index}"))?;
    ensure!(
        reply.trim() == "ok",
        "Hyprland could not switch keyboard layout: {reply}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_display_modes_and_generates_escaped_lua_rules() {
        assert_eq!(native_mode("1920x1080@60.000Hz").unwrap(), "1920x1080@60.000");
        assert!(native_mode("1920x1080@0Hz").is_err());
        assert!(native_mode("bad;mode").is_err());

        let r = display_rule("DP-1", 0, 0, "2560x1440@144.000Hz", 1.25, 0).unwrap();
        assert_eq!(
            r,
            "hl.monitor({ output = \"DP-1\", mode = \"2560x1440@144.000\", position = \"0x0\", scale = \"1.25\", transform = 0 })"
        );
        assert_eq!(lua_quote("a\"b\\c"), "\"a\\\"b\\\\c\"");
    }
}
