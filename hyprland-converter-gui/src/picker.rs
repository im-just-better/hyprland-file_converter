//! The "Convert a file…" dialog.
//!
//! The desktop portal shows the dialog that fits the desktop. `zenity` and
//! `kdialog` cover desktops without a portal for files.

use crate::capture::listed_paths;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use zbus::MatchRule;
use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const TITLE: &str = "Choose a file to convert";

/// Asks for a file and returns it as chosen, supported or not: the caller says
/// what is wrong with it. `None` when cancelled or without a dialog.
pub fn pick_file() -> Option<PathBuf> {
    let uris = ask_portal().or_else(|| {
        ask_program("zenity", &["--file-selection", "--title", TITLE])
            .or_else(|| ask_program("kdialog", &["--title", TITLE, "--getopenfilename"]))
    });
    if uris.is_none() {
        crate::report(
            "No file dialog",
            "no file dialog; install xdg-desktop-portal-gtk or zenity",
        );
    }
    listed_paths(&uris?).next()
}

/// Returns the chosen URIs, which are empty when the dialog was cancelled, or
/// `None` without a portal.
fn ask_portal() -> Option<String> {
    let connection = Connection::session().ok()?;
    let token = format!("hyprland_converter_{}", std::process::id());
    let sender = connection.unique_name()?.trim_start_matches(':');
    let request = format!(
        "/org/freedesktop/portal/desktop/request/{}/{token}",
        sender.replace('.', "_")
    );
    // Listen before asking, so the answer cannot be missed.
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.portal.Request")
        .ok()?
        .member("Response")
        .ok()?
        .path(request)
        .ok()?
        .build();
    let mut answers = MessageIterator::for_match_rule(rule, &connection, None).ok()?;

    let options = HashMap::from([("handle_token", Value::from(token))]);
    connection
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.FileChooser"),
            "OpenFile",
            &("", TITLE, options),
        )
        .ok()?
        .body()
        .deserialize::<OwnedObjectPath>()
        .ok()?;

    let answer = answers.next()?.ok()?;
    let (_, mut results): (u32, HashMap<String, OwnedValue>) = answer.body().deserialize().ok()?;
    let uris = results
        .remove("uris")
        .and_then(|uris| Vec::<String>::try_from(uris).ok());
    Some(uris.unwrap_or_default().join("\n"))
}

fn ask_program(program: &str, arguments: &[&str]) -> Option<String> {
    let output = Command::new(program).args(arguments).output().ok()?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}
