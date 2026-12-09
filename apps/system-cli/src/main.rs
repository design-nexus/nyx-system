//! nyx-system: the System Manager and the configuration layers from a terminal.

mod exit;
mod progress;
mod update;

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use nyx_catalog::{Catalog, Found, Installed, Scope, Tier};
use nyx_config::Layers;
use nyx_system_proto::{Change, GROUPS, Generation, SERVICES, SystemProxy, SystemSettings};
use std::collections::BTreeSet;

const USAGE: &str = "\
nyx-system: NyxOS's system settings, packages, services and generations

  nyx-system settings                     The system layer's settings
  nyx-system set NAME VALUE               hostname, time-zone, locale, keyboard,
                                          theme, boot-theme, login-theme
  nyx-system unset NAME                   Back to the distribution's value
  nyx-system install [--accept-unfree] PACKAGE...
                                          nixpkgs packages for everyone (accepting
                                          the licenses of unfree ones)
  nyx-system remove PACKAGE...
  nyx-system services                     The services NyxOS manages here
  nyx-system service NAME on|off|default
  nyx-system app NAME on|off|default      A Nyx app (mail, media-player, ...)
  nyx-system firewall on|off|default
  nyx-system firewall killswitch on|off|default
  nyx-system port open|close PORT tcp|udp In the firewall
  nyx-system power KEY ACTION|default     HandleLidSwitch suspend, HandlePowerKey ...
  nyx-system power charge-limit 80|100|default
  nyx-system tor bridges [LINE...|--clear]
                                          Tor pluggable-transport bridges
  nyx-system person add NAME 'FULL NAME' [--admin] [--password-stdin]
  nyx-system person remove NAME           An account NyxOS made (its home stays)
  nyx-system person admin NAME on|off
  nyx-system full-name USER 'FULL NAME'
  nyx-system password USER                Reads the new password from stdin
  nyx-system mount add ID JSON [--login-stdin]
                                          A drive or share at startup (JSON: what,
                                          dir, fsType, options), its login from stdin
  nyx-system mount remove ID
  nyx-system hardware                     What this computer has (graphics, processor,
                                          battery, Bluetooth, virtual machine)
  nyx-system hardware apply               Set NyxOS up for it (drivers, power, firmware)
  nyx-system nvidia-driver on|off         NVIDIA's own driver (unfree) or nouveau
  nyx-system groups                       The groups NyxOS manages here
  nyx-system group add|remove GROUP USER
  nyx-system apply JSON|-                 Typed changes (nyx-system-proto's Change
                                          list), from the argument or stdin
{UPDATE}
  nyx-system generations
  nyx-system rollback                     Back to the previous generation
  nyx-system clean [DAYS]                 Remove generations older than DAYS (14) and
                                          packages nothing needs
  nyx-system clean-logs [MB]              Shrink the system log to MB (200)

  nyx-system catalog [SECTION]            The software catalog (* installed)
  nyx-system catalog presets
  nyx-system catalog search TERM...       Items by name, alias or summary
  nyx-system catalog installed --json     Yours (your profile), and what's installed
                                          for everyone that could be yours
  nyx-system catalog install [--preset P]... [NAME]... [--yes] [--or-profile]
                                          By id, name or alias: per-user items into
                                          your Nix profile, system ones for everyone;
                                          --or-profile: other names are packages from
                                          the channel, for you
  nyx-system catalog remove NAME... [--yes] [--or-profile]
                                          Wherever it's installed (--or-profile: or a
                                          package in your profile)
  nyx-system catalog move NAME...|--all [--yes]
                                          Per-user software installed for everyone,
                                          into your own profile
  nyx-system trust-apps                   Trust the Nyx apps in your profile (done
                                          after each change and at sign-in)

  nyx-system default set DOMAIN KEY VALUE Every user's default (VALUE is TOML)
  nyx-system default reset DOMAIN KEY
  nyx-system config show DOMAIN           The merged settings, with layers
  nyx-system config get DOMAIN KEY [--below-user]
  nyx-system config set DOMAIN KEY VALUE  Your own setting (VALUE is TOML)
  nyx-system config reset DOMAIN KEY
  nyx-system config describe              All unified Config1 settings & schema
  nyx-system config get-id ID...          Read unified Config1 settings
  nyx-system config set-id ID VALUE [--yes]
                                          Set unified Config1 setting (JSON or TOML)
  nyx-system config history               History of tracked user-layer changes
  nyx-system config rollback REV [--dry-run]
  nyx-system config export [--output FILE]
  nyx-system config apply FILE [--only ID...] [--dry-run]
  nyx-system config profile save NAME [FILE]
  nyx-system config profile load NAME
  nyx-system config profile apply NAME [--only ID...] [--dry-run]
  nyx-system config reset-all --yes

  nyx-system sync <status|init|trust|revoke|select|override|exchange|publish|receive|resolve|recover>
  nyx-system automation <list|put|remove|run|history|enable|disable>
  nyx-system info [TOPIC...]               Live system telemetry snapshot (SystemInfo1)
  nyx-system health                       Lightweight system & user health overview
  nyx-system diagnostics [UNIT] [--lines N]
                                          Journal errors, crashes & update diagnostics
  nyx-system services-live                Live system & user systemd service catalog
  nyx-system keep-awake on|off|status     Inhibit idle sleep (nyx-keep-awake.service)
  nyx-system taildrop-receive on|off|status
                                          Receive Taildrop files (nyx-tailscale-receive)

Changes to the system are built first and only switched to when the build works.
";

fn usage() -> String {
    USAGE.replace("{UPDATE}", update::USAGE)
}

fn change(name: &str, value: Option<String>) -> Result<Change> {
    Ok(match name {
        "hostname" => Change::Hostname { value },
        "time-zone" | "timezone" => Change::TimeZone { value },
        "locale" => Change::Locale { value },
        "keyboard" | "keyboard-layout" => Change::KeyboardLayout { value },
        "theme" => Change::SystemTheme { value },
        "boot-theme" => Change::BootTheme { value },
        "login-theme" => Change::LoginTheme { value },
        _ => bail!("unknown setting {name}; see nyx-system --help"),
    })
}

/// A TOML value as typed (`true`, `12`, `"x"`, `[1, 2]`), or else the text itself.
fn value(text: &str) -> toml::Value {
    format!("v = {text}")
        .parse::<toml::Table>()
        .ok()
        .and_then(|mut t| t.remove("v"))
        .unwrap_or_else(|| toml::Value::String(text.into()))
}

async fn installed(p: &SystemProxy<'static>) -> Result<Installed> {
    let s: SystemSettings = serde_json::from_str(&p.settings().await?)?;
    Ok(Installed::probe(s))
}

/// Catalog ids for `names` (ids, names, aliases, commands, packages), asking which one a
/// name means when it fits several. With `others`, names the catalog doesn't have go
/// there instead of failing.
fn resolve_names(c: &Catalog, names: &[&str], ask: bool, mut others: Option<&mut Vec<String>>) -> Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    for name in names {
        match c.resolve(name) {
            Found::One(i) => {
                ids.insert(i.id.clone());
            }
            Found::Many(items) => {
                let options: Vec<(String, String)> =
                    items.iter().map(|i| (i.id.clone(), format!("{}: {}", i.name, i.summary))).collect();
                ids.insert(items[exit::choose(name, &options, ask)?].id.clone());
            }
            Found::None => match others.as_deref_mut() {
                Some(o) => o.push(name.to_string()),
                None => {
                    return Err(exit::fail(
                        exit::NAME,
                        format!("nothing in the catalog is called {name} (nyx-system catalog search {name})"),
                    ));
                }
            },
        }
    }
    Ok(ids)
}

/// What's being installed or removed, by name: "NordVPN and Mullvad VPN".
fn names_of(c: &Catalog, ids: &BTreeSet<String>, others: &[String]) -> String {
    let mut names: Vec<String> = ids.iter().map(|id| c.item(id).map(|i| i.name.clone()).unwrap_or_else(|| id.clone())).collect();
    names.extend(others.iter().cloned());
    match names.len() {
        0 => "nothing".into(),
        1 => names.remove(0),
        _ => {
            let last = names.pop().unwrap_or_default();
            format!("{} and {last}", names.join(", "))
        }
    }
}

fn scope_label(i: &nyx_catalog::Item) -> &'static str {
    match i.scope() {
        Scope::User => "for you",
        Scope::System => "for everyone",
    }
}

async fn catalog(args: &[&str]) -> Result<()> {
    let c = Catalog::load()?;
    let yes = args.contains(&"--yes");
    let or_profile = args.contains(&"--or-profile");
    let all = args.contains(&"--all");
    let args: Vec<&str> = args.iter().copied().filter(|a| !matches!(*a, "--yes" | "--or-profile" | "--all")).collect();
    match args.as_slice() {
        [] | [_] if args.first().is_none_or(|s| c.section(s).is_some()) => {
            let have = installed(&proxy().await?).await?;
            for s in c.sections.iter().filter(|s| args.is_empty() || args[0] == s.id) {
                println!("{} ({})", s.name, s.id);
                for i in c.items_in(&s.id, &[Tier::Base, Tier::Welcome, Tier::Store]) {
                    let mark = if have.has(i) { "*" } else { " " };
                    let tier = match i.tier {
                        Tier::Base => "base",
                        Tier::Welcome => "",
                        Tier::Store => "store",
                    };
                    println!("  {mark} {:<16} {:<5} {}: {} ({})", i.id, tier, i.name, i.summary, scope_label(i));
                }
            }
        }
        ["presets"] => {
            for p in &c.presets {
                println!("{:<14} {}: {}\n               {}", p.id, p.name, p.summary, p.items.join(", "));
            }
        }
        // What's yours (your profile) and what's installed for everyone that could be,
        // as JSON for Settings.
        ["installed", "--json"] => {
            let have = installed(&proxy().await?).await?;
            #[derive(serde::Serialize)]
            struct Mine {
                /// What `catalog remove --or-profile` takes: the item's id, or the element.
                id: String,
                name: String,
                version: Option<String>,
                from: String,
            }
            /// A per-user item installed for everyone: `catalog move` takes its id.
            #[derive(serde::Serialize)]
            struct Movable {
                id: String,
                name: String,
                packages: Vec<String>,
                nyx: Vec<String>,
            }
            #[derive(serde::Serialize)]
            #[serde(rename_all = "camelCase")]
            struct Out {
                for_you: Vec<Mine>,
                movable: Vec<Movable>,
            }
            let for_you = have
                .profile
                .iter()
                .map(|e| {
                    let item = e.package().and_then(|a| c.items.iter().find(|i| i.profile_attrs().iter().any(|x| x == a)));
                    let item = item.or_else(|| c.items.iter().find(|i| i.profile.as_deref() == Some(e.reference().as_str())));
                    Mine {
                        id: item.map(|i| i.id.clone()).unwrap_or_else(|| e.name.clone()),
                        name: item.map(|i| i.name.clone()).unwrap_or_else(|| e.name.clone()),
                        version: e.version(),
                        from: e.reference(),
                    }
                })
                .collect();
            let movable = c
                .system_wide(&have)
                .map(|i| Movable { id: i.id.clone(), name: i.name.clone(), packages: i.packages.clone(), nyx: i.nyx.clone() })
                .collect();
            println!("{}", serde_json::to_string_pretty(&Out { for_you, movable })?);
        }
        ["search", terms @ ..] if !terms.is_empty() => {
            let hits = c.search(&terms.join(" "));
            if hits.is_empty() {
                return Err(exit::fail(exit::NAME, "nothing in the catalog matches"));
            }
            let have = Installed::probe(SystemSettings::default());
            let settings = match proxy().await {
                Ok(p) => p.settings().await.ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
                Err(_) => SystemSettings::default(),
            };
            let have = Installed { settings, ..have };
            for i in hits {
                let mark = if have.has(i) { "*" } else { " " };
                println!("{mark} {:<18} {}: {} ({})", i.id, i.name, i.summary, scope_label(i));
            }
        }
        ["install", rest @ ..] => {
            let mut ids = BTreeSet::new();
            let mut names = Vec::new();
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                if *a == "--preset" {
                    ids.extend(c.presets(&[it.next().context("--preset needs a name")?])?);
                } else {
                    names.push(*a);
                }
            }
            let mut others = Vec::new();
            ids.extend(resolve_names(&c, &names, !yes, or_profile.then_some(&mut others))?);
            if ids.is_empty() && others.is_empty() {
                return Err(exit::fail(exit::USAGE, "name items or presets to install"));
            }
            let p = proxy().await?;
            let user = std::env::var("USER").context("USER isn't set")?;
            let have = installed(&p).await?;
            let mut plan = c.plan(&ids, &user, &have)?;
            // Not in the catalog: a package from the channel, for the user.
            for name in &others {
                if !nyx_system_proto::valid_package(name) {
                    return Err(exit::fail(exit::NAME, format!("{name} isn't a package name")));
                }
                if !have.profile_attrs.contains(name.as_str()) {
                    plan.profiles.push(have.reference(name));
                }
            }
            if plan.is_empty() {
                println!("Everything's already installed.");
                return Ok(());
            }
            let names = names_of(&c, &ids, &others);
            println!("To install: {names}");
            if plan.rebuilds() {
                println!("  · for everyone, in one rebuild of the system");
            }
            for f in &plan.flatpaks {
                println!("  · {f} from Flathub, for you");
            }
            for f in plan.profiles.iter().filter(|f| !others.iter().any(|o| f.ends_with(&format!("#{o}")))) {
                println!("  · {f}, for you");
            }
            for consent in &plan.consent {
                println!("  ! {}", consent.describe());
            }
            let question = if plan.rebuilds() {
                "Install? The system is rebuilt once, which asks for the administrator's password."
            } else {
                "Install?"
            };
            if !yes && !exit::confirm(question)? {
                return Err(exit::fail(exit::DECLINED, "nothing was changed"));
            }
            if plan.rebuilds() {
                let json = serde_json::to_string(&plan.changes)?;
                progress::run(&p, &format!("Installing {names}"), &format!("{names} installed"), p.apply(&json)).await?;
            }
            nyx_catalog::flatpak(&plan.flatpaks, true, |l| eprintln!("{l}"))?;
            nyx_catalog::nix_profile(&plan.profiles, true, |l| eprintln!("{l}"))?;
            if !plan.rebuilds() {
                eprintln!("\n● Done: {names} installed");
            }
        }
        ["remove", names @ ..] if !names.is_empty() => {
            let p = proxy().await?;
            let have = installed(&p).await?;
            let mut others = Vec::new();
            let ids = resolve_names(&c, names, !yes, or_profile.then_some(&mut others))?;
            let mut plan = c.removal(&ids, &have)?;
            for name in &others {
                let found: Vec<String> = have
                    .profile
                    .iter()
                    .filter(|e| e.name == *name || e.package() == Some(name.as_str()))
                    .map(|e| e.reference())
                    .collect();
                if found.is_empty() {
                    return Err(exit::fail(exit::NAME, format!("nothing installed is called {name} (nyx list)")));
                }
                plan.profiles.extend(found);
            }
            if plan.is_empty() {
                println!("None of those are installed.");
                return Ok(());
            }
            let removed = names_of(&c, &ids, &others);
            if plan.rebuilds() {
                let json = serde_json::to_string(&plan.changes)?;
                progress::run(&p, &format!("Removing {removed}"), &format!("{removed} removed"), p.apply(&json)).await?;
            }
            nyx_catalog::flatpak(&plan.flatpaks, false, |l| eprintln!("{l}"))?;
            nyx_catalog::nix_profile(&plan.profiles, false, |l| eprintln!("{l}"))?;
            if !plan.rebuilds() {
                eprintln!("\n● Done: {removed} removed");
            }
        }
        // Per-user software NyxOS installed for everyone, into this person's profile.
        ["move", names @ ..] if all || !names.is_empty() => {
            let p = proxy().await?;
            let have = installed(&p).await?;
            let ids: BTreeSet<String> =
                if all { c.system_wide(&have).map(|i| i.id.clone()).collect() } else { resolve_names(&c, names, !yes, None)? };
            if ids.is_empty() {
                println!("Nothing per-user is installed for everyone.");
                return Ok(());
            }
            let plan = c.moving(&ids, &have)?;
            for f in &plan.profiles {
                println!("  nix profile {f} (for you)");
            }
            println!("  then removed from everyone's packages (one rebuild); other accounts install their own");
            for consent in &plan.consent {
                println!("! {}", consent.describe());
            }
            if !yes && !exit::confirm("Move?")? {
                return Err(exit::fail(exit::DECLINED, "nothing was changed"));
            }
            nyx_catalog::nix_profile(&plan.profiles, true, |l| eprintln!("{l}"))?;
            if plan.rebuilds() {
                let json = serde_json::to_string(&plan.changes)?;
                progress::run(&p, "Moving it to your own apps", "moved to your own apps", p.apply(&json)).await?;
            }
        }
        _ => return Err(exit::fail(exit::USAGE, "see nyx-system --help")),
    }
    Ok(())
}

fn on_off(state: &str) -> Result<Option<bool>> {
    Ok(match state {
        "on" => Some(true),
        "off" => Some(false),
        "default" => None,
        _ => bail!("say on, off or default"),
    })
}

async fn proxy() -> Result<SystemProxy<'static>> {
    let conn = zbus::Connection::system().await.context("can't reach the system bus")?;
    Ok(SystemProxy::new(&conn).await?)
}

/// Run a long call while printing the manager's progress.
async fn with_progress<F, T>(p: &SystemProxy<'static>, call: F) -> Result<T>
where
    F: std::future::Future<Output = zbus::Result<T>>,
{
    let mut lines = p.receive_progress().await?;
    let printer = tokio::spawn(async move {
        while let Some(signal) = lines.next().await {
            if let Ok(args) = signal.args() {
                eprintln!("{}", args.line());
            }
        }
    });
    let result = call.await;
    printer.abort();
    Ok(result?)
}

async fn apply(changes: Vec<Change>) -> Result<()> {
    for c in &changes {
        c.validate()?;
    }
    let p = proxy().await?;
    let json = serde_json::to_string(&changes)?;
    progress::run(&p, "Changing the system", "the change is in place", p.apply(&json)).await?;
    Ok(())
}

fn print_layers(table: &toml::Table, domain: &str, layers: &Layers, prefix: &str) -> Result<()> {
    for (k, v) in table {
        let key = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        match v {
            toml::Value::Table(t) => print_layers(t, domain, layers, &key)?,
            v => {
                let layer = layers.get(domain, &key)?.map(|(_, l)| l.name()).unwrap_or("");
                println!("{key} = {v}  ({layer})");
            }
        }
    }
    Ok(())
}

async fn run(args: &[&str]) -> Result<()> {
    let layers = Layers::standard();
    match args {
        [] | ["help" | "--help" | "-h"] => print!("{}", usage()),
        ["settings"] => {
            let s: SystemSettings = serde_json::from_str(&proxy().await?.settings().await?)?;
            println!("{}", serde_json::to_string_pretty(&s)?);
        }
        ["set", name, v] => apply(vec![change(name, Some(v.to_string()))?]).await?,
        ["unset", name] => apply(vec![change(name, None)?]).await?,
        ["install", "--accept-unfree", packages @ ..] if !packages.is_empty() => {
            let packages: Vec<String> = packages.iter().map(|s| s.to_string()).collect();
            apply(vec![Change::AddPackages { unfree: packages.clone(), packages }]).await?
        }
        ["install", packages @ ..] if !packages.is_empty() => {
            apply(vec![Change::AddPackages { packages: packages.iter().map(|s| s.to_string()).collect(), unfree: Vec::new() }])
                .await?
        }
        ["remove", packages @ ..] if !packages.is_empty() => {
            apply(vec![Change::RemovePackages { packages: packages.iter().map(|s| s.to_string()).collect() }]).await?
        }
        ["services"] => {
            let s: SystemSettings = serde_json::from_str(&proxy().await?.settings().await?)?;
            for (name, what) in SERVICES {
                let state = match s.services.get(*name) {
                    Some(true) => "on",
                    Some(false) => "off",
                    None => "default",
                };
                println!("{name:<10} {state:<8} {what}");
            }
        }
        ["service", name, state] => apply(vec![Change::Service { name: name.to_string(), enabled: on_off(state)? }]).await?,
        ["app", name, state] => apply(vec![Change::NyxApp { name: name.to_string(), enabled: on_off(state)? }]).await?,
        ["firewall", "killswitch", state] => {
            apply(vec![Change::VpnKillswitch { enabled: on_off(state)? }]).await?
        }
        ["firewall", state] => apply(vec![Change::Firewall { enabled: on_off(state)? }]).await?,
        ["tor", "bridges", "--clear"] => {
            apply(vec![Change::TorBridges { bridges: Vec::new() }]).await?
        }
        ["tor", "bridges", lines @ ..] if !lines.is_empty() => {
            apply(vec![Change::TorBridges {
                bridges: lines.iter().map(|s| s.to_string()).collect(),
            }])
            .await?
        }
        ["tor", "bridges"] => {
            let s: SystemSettings = serde_json::from_str(&proxy().await?.settings().await?)?;
            for b in &s.tor_bridges {
                println!("{b}");
            }
        }
        ["hardware"] => {
            let h = nyx_system_proto::hardware::detect(std::path::Path::new("/"));
            for g in &h.gpus {
                println!("graphics    {} at {}", g.vendor, g.bus);
            }
            println!("processor   {}", h.cpu.as_deref().unwrap_or("unknown"));
            println!("battery     {}", if h.battery { "yes" } else { "no" });
            println!("bluetooth   {}", if h.bluetooth { "yes" } else { "no" });
            println!("virtual     {}", h.virtual_machine.as_deref().unwrap_or("no"));
        }
        ["hardware", "apply"] => apply(vec![Change::Hardware { hardware: Default::default() }]).await?,
        ["nvidia-driver", state] => {
            let proprietary = match *state {
                "on" => true,
                "off" => false,
                other => bail!("on or off, not {other}"),
            };
            apply(vec![Change::NvidiaDriver { proprietary }]).await?
        }
        ["port", how @ ("open" | "close"), port, protocol] => {
            let port: u16 = port.parse().context("a port is a number from 1 to 65535")?;
            apply(vec![Change::FirewallPort { port, protocol: protocol.to_string(), open: *how == "open" }]).await?
        }
        ["power", "charge-limit", val] => {
            let limit = match *val {
                "80" => Some(80),
                "100" => Some(100),
                "default" => None,
                other => bail!("80, 100 or default, not {other}"),
            };
            apply(vec![Change::ChargeLimit { limit }]).await?
        }
        ["power", key, action] => {
            let action = (*action != "default").then(|| action.to_string());
            apply(vec![Change::Power { key: key.to_string(), action }]).await?
        }
        ["person", "add", name, full_name, rest @ ..] if rest.iter().all(|a| matches!(*a, "--admin" | "--password-stdin")) => {
            let admin = rest.contains(&"--admin");
            if rest.contains(&"--password-stdin") {
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                let p = proxy().await?;
                let password = line.trim_end_matches(['\n', '\r']).to_string();
                println!("{}", with_progress(&p, p.add_person(name, full_name, admin, &password)).await?);
            } else {
                apply(vec![Change::AddPerson { name: name.to_string(), full_name: full_name.to_string(), admin }]).await?
            }
        }
        ["person", "remove", name] => apply(vec![Change::RemovePerson { name: name.to_string() }]).await?,
        ["person", "admin", name, state @ ("on" | "off")] => {
            apply(vec![Change::PersonAdmin { name: name.to_string(), admin: *state == "on" }]).await?
        }
        ["full-name", user, full_name] => {
            apply(vec![Change::FullName { user: user.to_string(), full_name: full_name.to_string() }]).await?
        }
        ["password", user] => {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            proxy().await?.set_password(user, line.trim_end_matches(['\n', '\r'])).await?;
        }
        ["mount", "add", id, json, rest @ ..] if rest.iter().all(|a| *a == "--login-stdin") => {
            let mut login = String::new();
            if !rest.is_empty() {
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut login)?;
            }
            let p = proxy().await?;
            println!("{}", with_progress(&p, p.add_mount(id, json, login.trim())).await?);
        }
        ["mount", "remove", id] => apply(vec![Change::RemoveMount { id: id.to_string() }]).await?,
        ["groups"] => {
            let s: SystemSettings = serde_json::from_str(&proxy().await?.settings().await?)?;
            for (name, what) in GROUPS {
                let users = s.groups.get(*name).map(|u| u.iter().cloned().collect::<Vec<_>>().join(", ")).unwrap_or_default();
                println!("{name:<12} {what}{}", if users.is_empty() { String::new() } else { format!(": {users}") });
            }
        }
        ["group", how @ ("add" | "remove"), group, user] => {
            apply(vec![Change::GroupMember { group: group.to_string(), user: user.to_string(), member: *how == "add" }]).await?
        }
        ["apply", json] => {
            let text = if *json == "-" {
                let mut s = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
                s
            } else {
                json.to_string()
            };
            let changes: Vec<Change> = serde_json::from_str(&text).context("not a list of changes")?;
            if changes.is_empty() {
                bail!("no changes given");
            }
            apply(changes).await?
        }
        ["update", rest @ ..] => update::run(rest).await?,
        ["rollback"] => {
            let p = proxy().await?;
            progress::run(&p, "Going back to the previous system", "the previous system is back", p.rollback()).await?;
        }
        ["clean", rest @ ..] if rest.len() <= 1 => {
            let days: u32 = rest.first().map(|d| d.parse()).transpose().context("DAYS is a number")?.unwrap_or(14);
            let p = proxy().await?;
            println!("{}", with_progress(&p, p.collect_garbage(days)).await?);
        }
        ["clean-logs", rest @ ..] if rest.len() <= 1 => {
            let mb: u32 = rest.first().map(|d| d.parse()).transpose().context("MB is a number")?.unwrap_or(200);
            let p = proxy().await?;
            println!("{}", with_progress(&p, p.vacuum_journal(mb)).await?);
        }
        ["generations"] => {
            let list: Vec<Generation> = serde_json::from_str(&proxy().await?.generations().await?)?;
            for g in list {
                println!("{}{:>5}  {}  {}", if g.current { "*" } else { " " }, g.number, local_time(g.created), g.version);
            }
        }
        ["catalog", rest @ ..] => catalog(rest).await?,
        ["trust-apps"] => println!("{} Nyx apps in your profile are trusted", proxy().await?.trust_apps().await?),
        ["default", "set", domain, key, v] => {
            proxy().await?.set_default(domain, key, &serde_json::to_string(&value(v))?).await?;
        }
        ["default", "reset", domain, key] => proxy().await?.reset_default(domain, key).await?,
        ["config", "show", domain] => print_layers(&layers.merged(domain)?, domain, &layers, "")?,
        ["config", "get", domain, key, rest @ ..] => {
            // --below-user: the value a new user starts with, from defaults and the system.
            let probe = match rest {
                ["--below-user"] => Layers { user: std::path::PathBuf::from("/nonexistent"), ..layers.clone() },
                [] => layers.clone(),
                _ => bail!("unknown option {}", rest.join(" ")),
            };
            match probe.get(domain, key)? {
                Some((toml::Value::String(s), _)) => println!("{s}"),
                Some((v, _)) => println!("{v}"),
                None => std::process::exit(1),
            }
        }
        ["config", "set", domain, key, v] => layers.set_tracked(domain, key, value(v), "cli")?,
        ["config", "reset", domain, key] => layers.reset_tracked(domain, key, "cli")?,
        ["config", "describe"] => {
            let p = config_proxy().await?;
            println!("{}", p.call::<_, _, String>("Describe", &()).await?);
        }
        ["config", "get-id", ids @ ..] if !ids.is_empty() => {
            let p = config_proxy().await?;
            let list: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
            println!("{}", p.call::<_, _, String>("GetValues", &(list, "")).await?);
        }
        ["config", "set-id", id, val] => {
            let p = config_proxy().await?;
            let json_val = serde_json::to_string(&nyx_config::portable::toml_to_json(&value(val))?)?;
            println!("{}", p.call::<_, _, String>("SetValue", &(*id, "", json_val)).await?);
        }
        ["config", "set-id", id, val, "--yes"] => {
            let p = config_proxy().await?;
            let json_val = serde_json::to_string(&nyx_config::portable::toml_to_json(&value(val))?)?;
            if id.starts_with("system.") {
                let (rev, _): (u64, u32) = p.call("PrepareSet", &(*id, "", json_val)).await?;
                println!("{}", p.call::<_, _, String>("ConfirmSet", &(rev, true)).await?);
            } else {
                println!("{}", p.call::<_, _, String>("SetValue", &(*id, "", json_val)).await?);
            }
        }
        ["config", "profile", "save", name] => {
            let p = config_proxy().await?;
            let doc: String = p.call("Export", &()).await?;
            p.call::<_, _, ()>("SaveProfile", &(*name, doc)).await?;
        }
        ["config", "profile", "save", name, file] => {
            let p = config_proxy().await?;
            let doc = std::fs::read_to_string(file).with_context(|| format!("reading {file}"))?;
            p.call::<_, _, ()>("SaveProfile", &(*name, doc)).await?;
        }
        ["config", "profile", "load", name] => {
            let p = config_proxy().await?;
            println!("{}", p.call::<_, _, String>("LoadProfile", &(*name,)).await?);
        }
        ["config", "profile", "apply", name, rest @ ..] => {
            let p = config_proxy().await?;
            let doc: String = p.call("LoadProfile", &(*name,)).await?;
            let (only, dry_run) = parse_apply_flags(rest)?;
            let ids = only.unwrap_or_default();
            println!("{}", p.call::<_, _, String>("ApplySelected", &(doc, ids, dry_run)).await?);
        }
        ["config", "reset-all", "--yes"] => {
            let p = config_proxy().await?;
            println!("{}", p.call::<_, _, String>("ResetAll", &()).await?);
        }
        ["config", "history"] => match config_proxy().await {
            Ok(p) => {
                let out: String = p.call("History", &(100u32,)).await?;
                println!("{out}");
            }
            Err(_) => {
                let entries = nyx_config::history::Journal::standard()?.list()?;
                println!("{}", serde_json::to_string_pretty(&entries)?);
            }
        },
        ["config", "rollback", rev, rest @ ..] => {
            let rev: u64 = rev.parse().context("revision must be a number")?;
            let dry_run = match rest {
                [] => false,
                ["--dry-run"] => true,
                _ => bail!("unknown option {}", rest.join(" ")),
            };
            match config_proxy().await {
                Ok(p) => {
                    let out: String = p.call("Rollback", &(rev, dry_run)).await?;
                    println!("{out}");
                }
                Err(_) => {
                    let report = nyx_config::history::Journal::standard()?.rollback(&layers, rev, dry_run)?;
                    println!("{}", serde_json::to_string_pretty(&report)?);
                }
            }
        }
        ["config", "export"] => match config_proxy().await {
            Ok(p) => {
                let out: String = p.call("Export", &()).await?;
                println!("{out}");
            }
            Err(_) => {
                let bundle = nyx_config::portable::export_user(&layers)?;
                println!("{}", serde_json::to_string_pretty(&bundle)?);
            }
        },
        ["config", "export", "--output", file] => {
            let text = match config_proxy().await {
                Ok(p) => p.call::<_, _, String>("Export", &()).await?,
                Err(_) => {
                    let bundle = nyx_config::portable::export_user(&layers)?;
                    serde_json::to_string_pretty(&bundle)?
                }
            };
            std::fs::write(file, text)?;
        }
        ["config", "apply", file, rest @ ..] => {
            let raw = std::fs::read_to_string(file).with_context(|| format!("reading {file}"))?;
            let (only, dry_run) = parse_apply_flags(rest)?;
            if let Ok(p) = config_proxy().await {
                let ids = only.unwrap_or_default();
                let out: String = p.call("ApplySelected", &(raw, ids, dry_run)).await?;
                println!("{out}");
            } else {
                let bundle = nyx_config::portable::parse_bundle(&raw)?;
                let report = nyx_config::portable::apply_bundle(
                    &layers,
                    &bundle,
                    only.as_deref(),
                    dry_run,
                    "apply",
                )?;
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
        }
        ["sync", rest @ ..] => run_sync(rest).await?,
        ["automation", rest @ ..] => run_automation(rest).await?,
        ["info", rest @ ..] => run_sysinfo("info", rest).await?,
        ["health"] => run_sysinfo("health", &[]).await?,
        ["diagnostics", rest @ ..] => run_sysinfo("diagnostics", rest).await?,
        ["services-live"] => run_sysinfo("services-live", &[]).await?,
        ["keep-awake", action] => run_keep_awake(action)?,
        ["taildrop-receive", action] => run_taildrop_receive(action)?,
        _ => {
            eprint!("{}", usage());
            std::process::exit(exit::USAGE);
        }
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Err(e) = run(&args).await {
        if !e.chain().any(|c| c.is::<exit::Shown>()) {
            eprintln!("nyx-system: {e:#}");
        }
        std::process::exit(exit::code(&e));
    }
}

fn parse_apply_flags(rest: &[&str]) -> Result<(Option<Vec<String>>, bool)> {
    let mut only = Vec::new();
    let mut dry_run = false;
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            "--dry-run" => dry_run = true,
            "--only" => {
                i += 1;
                let id = rest.get(i).context("--only requires a setting ID")?;
                only.push((*id).to_owned());
            }
            other => bail!("unknown option {other}"),
        }
        i += 1;
    }
    Ok(((!only.is_empty()).then_some(only), dry_run))
}

async fn config_proxy() -> Result<zbus::Proxy<'static>> {
    let conn = zbus::Connection::session().await?;
    let proxy = zbus::Proxy::new(
        &conn,
        "io.github.design_nexus.nyx.Config1",
        "/io/github/design_nexus/nyx/Config1",
        "io.github.design_nexus.nyx.Config1",
    )
    .await?;
    // Verify the bus name is owned so callers can fall back to local nyx-config when offline.
    let dbus = zbus::fdo::DBusProxy::new(&conn).await?;
    if !dbus
        .name_has_owner("io.github.design_nexus.nyx.Config1".try_into()?)
        .await?
    {
        bail!("Config1 service is not running");
    }
    Ok(proxy)
}

async fn sync_proxy() -> Result<zbus::Proxy<'static>> {
    let conn = zbus::Connection::session().await?;
    Ok(zbus::Proxy::new(
        &conn,
        "io.github.design_nexus.nyx.SettingsSync1",
        "/io/github/design_nexus/nyx/SettingsSync1",
        "io.github.design_nexus.nyx.SettingsSync1",
    )
    .await?)
}

async fn run_sync(args: &[&str]) -> Result<()> {
    let p = sync_proxy().await?;
    match args {
        ["status"] => println!("{}", p.call::<_, _, String>("Status", &()).await?),
        ["init", fp, "--yes"] => {
            p.call::<_, _, ()>("Init", &(*fp,)).await?;
        }
        ["trust", fp, "--yes"] => {
            p.call::<_, _, ()>("Trust", &(*fp,)).await?;
        }
        ["revoke", fp, "--yes"] => {
            p.call::<_, _, ()>("Revoke", &(*fp,)).await?;
        }
        ["select", rest @ .., "--yes"] if !rest.is_empty() => {
            let ids: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            p.call::<_, _, ()>("Select", &(ids,)).await?;
        }
        ["override", id, state, "--yes"] => {
            let enabled = match *state {
                "on" => true,
                "off" => false,
                other => bail!("on or off, not {other}"),
            };
            p.call::<_, _, ()>("SetOverride", &(*id, enabled)).await?;
        }
        ["publish", peer, file] => {
            let bytes: Vec<u8> = p.call("Publish", &(*peer,)).await?;
            std::fs::write(file, bytes)?;
        }
        ["receive", file, rest @ ..] => {
            let preview = match rest {
                ["--dry-run"] => true,
                ["--yes"] => false,
                _ => bail!("specify --dry-run or --yes"),
            };
            let bytes = std::fs::read(file).with_context(|| format!("reading {file}"))?;
            let reply: String = p.call("Receive", &(bytes, preview)).await?;
            println!("{reply}");
        }
        ["exchange", dir, rest @ ..] => {
            let preview = match rest {
                ["--dry-run"] => true,
                ["--yes"] => false,
                _ => bail!("specify --dry-run or --yes"),
            };
            let reply: String = p.call("Exchange", &(*dir, preview)).await?;
            println!("{reply}");
        }
        ["resolve", id, "local", "--yes"] => {
            let reply: String = p.call("Resolve", &(*id, "local", "")).await?;
            println!("{reply}");
        }
        ["resolve", id, val_json, "--yes"] => {
            let reply: String = p.call("Resolve", &(*id, "value", *val_json)).await?;
            println!("{reply}");
        }
        ["recover", "--retry", "--yes"] => {
            let reply: String = p.call("Recover", &(false,)).await?;
            println!("{reply}");
        }
        ["recover", "--keep-local", "--yes"] => {
            let reply: String = p.call("Recover", &(true,)).await?;
            println!("{reply}");
        }
        _ => bail!("unknown sync subcommand; see nyx-system --help"),
    }
    Ok(())
}

async fn automation_proxy() -> Result<zbus::Proxy<'static>> {
    let conn = zbus::Connection::session().await?;
    Ok(zbus::Proxy::new(
        &conn,
        "io.github.design_nexus.nyx.Automation1",
        "/io/github/design_nexus/nyx/Automation1",
        "io.github.design_nexus.nyx.Automation1",
    )
    .await?)
}

#[derive(serde::Deserialize, serde::Serialize, zbus::zvariant::Type)]
struct AutomationTrigger {
    kind: String,
    value: String,
}

#[derive(serde::Deserialize, serde::Serialize, zbus::zvariant::Type)]
struct AutomationCondition {
    topic: String,
    field: String,
    operator: String,
    value: String,
}

#[derive(serde::Deserialize, serde::Serialize, zbus::zvariant::Type)]
struct AutomationStep {
    action: String,
    parameters: std::collections::BTreeMap<String, String>,
}

#[derive(serde::Deserialize, serde::Serialize, zbus::zvariant::Type)]
struct AutomationWorkflow {
    id: String,
    enabled: bool,
    trigger: AutomationTrigger,
    conditions: Vec<AutomationCondition>,
    steps: Vec<AutomationStep>,
}

#[derive(serde::Deserialize, serde::Serialize, zbus::zvariant::Type)]
struct AutomationRecord {
    id: String,
    trigger: String,
    timestamp: u64,
    status: String,
    completed_steps: u32,
    message: String,
}

async fn run_automation(args: &[&str]) -> Result<()> {
    let p = automation_proxy().await?;
    match args {
        ["list"] => {
            let list: Vec<AutomationWorkflow> = p.call("List", &()).await?;
            println!("{}", serde_json::to_string_pretty(&list)?);
        }
        ["put", file, "--yes"] => {
            let text = std::fs::read_to_string(file).with_context(|| format!("reading {file}"))?;
            p.call::<_, _, ()>("PutToml", &(text, true)).await?;
        }
        ["remove", id, "--yes"] => {
            p.call::<_, _, ()>("Remove", &(*id, true)).await?;
        }
        ["enable", id, "--yes"] => {
            p.call::<_, _, ()>("SetEnabled", &(*id, true, true)).await?;
        }
        ["disable", id, "--yes"] => {
            p.call::<_, _, ()>("SetEnabled", &(*id, false, true)).await?;
        }
        ["run", id, "--yes"] => {
            let rec: AutomationRecord = p.call("Run", &(*id, "manual", true)).await?;
            println!("{}", serde_json::to_string_pretty(&rec)?);
        }
        ["run", id, "--calendar", "--yes"] => {
            let rec: AutomationRecord = p.call("Run", &(*id, "calendar", true)).await?;
            println!("{}", serde_json::to_string_pretty(&rec)?);
        }
        ["history"] => {
            let hist: Vec<AutomationRecord> = p.call("History", &()).await?;
            println!("{}", serde_json::to_string_pretty(&hist)?);
        }
        _ => bail!("unknown automation subcommand; see nyx-system --help"),
    }
    Ok(())
}

async fn sysinfo_proxy() -> Result<zbus::Proxy<'static>> {
    let conn = zbus::Connection::session().await?;
    Ok(zbus::Proxy::new_owned(
        conn,
        "io.github.design_nexus.nyx.SystemInfo1",
        "/io/github/design_nexus/nyx/SystemInfo1",
        "io.github.design_nexus.nyx.SystemInfo1",
    )
    .await?)
}

async fn run_sysinfo(cmd: &str, args: &[&str]) -> Result<()> {
    let p = sysinfo_proxy().await?;
    let json_text: String = match cmd {
        "info" => {
            if args.is_empty() {
                p.call("Info", &()).await?
            } else {
                let topics: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
                p.call("Snapshot", &(topics,)).await?
            }
        }
        "health" => p.call("Overview", &()).await?,
        "services-live" => p.call("ServiceCatalog", &()).await?,
        "diagnostics" => {
            let mut unit = String::new();
            let mut lines: u32 = 30;
            let mut i = 0;
            while i < args.len() {
                match args[i] {
                    "--lines" if i + 1 < args.len() => {
                        lines = args[i + 1].parse().context("Invalid --lines count")?;
                        i += 2;
                    }
                    flag if flag.starts_with("--lines=") => {
                        lines = flag["--lines=".len()..]
                            .parse()
                            .context("Invalid --lines count")?;
                        i += 1;
                    }
                    arg if !arg.starts_with('-') && unit.is_empty() => {
                        unit = arg.to_owned();
                        i += 1;
                    }
                    other => bail!("unexpected diagnostics argument: {other}"),
                }
            }
            p.call("Diagnostics", &(unit, lines)).await?
        }
        _ => bail!("unknown SystemInfo1 subcommand"),
    };
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&json_text) {
        println!("{}", serde_json::to_string_pretty(&parsed)?);
    } else {
        println!("{json_text}");
    }
    Ok(())
}

fn unit_is_active(unit: &str) -> bool {
    std::process::Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", unit])
        .status()
        .is_ok_and(|s| s.success())
}

fn run_transient_toggle(unit: &str, description: &str, cmd: &[&str], action: &str) -> Result<()> {
    match action {
        "on" | "start" => {
            if !unit_is_active(unit) {
                let status = std::process::Command::new("systemd-run")
                    .args(["--user", "--collect", "--unit", unit, "--description", description])
                    .args(cmd)
                    .status()?;
                if !status.success() {
                    bail!("failed to start {unit}");
                }
            }
            println!("{unit}: active");
        }
        "off" | "stop" => {
            if unit_is_active(unit) {
                let status = std::process::Command::new("systemctl")
                    .args(["--user", "stop", unit])
                    .status()?;
                if !status.success() {
                    bail!("failed to stop {unit}");
                }
            }
            println!("{unit}: inactive");
        }
        "status" => {
            println!("{}", if unit_is_active(unit) { "active" } else { "inactive" });
        }
        _ => bail!("expected on, off, or status"),
    }
    Ok(())
}

fn run_keep_awake(action: &str) -> Result<()> {
    run_transient_toggle(
        "nyx-keep-awake.service",
        "Keep awake (Nyx)",
        &["systemd-inhibit", "--what=idle", "--who=NyxOS", "--why=Keep awake", "sleep", "infinity"],
        action,
    )
}

fn run_taildrop_receive(action: &str) -> Result<()> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let downloads = format!("{home}/Downloads");
    run_transient_toggle(
        "nyx-tailscale-receive.service",
        "Receive Taildrop files (Nyx)",
        &["tailscale", "file", "get", "--loop", "--conflict=rename", &downloads],
        action,
    )
}

/// Seconds since the epoch as the local date and time, `2026-11-16 14:05`.
fn local_time(secs: i64) -> String {
    let t = secs as libc::time_t;
    // SAFETY: localtime_r and strftime write only into the buffers given.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return secs.to_string();
        }
        let mut buf = [0u8; 32];
        let n = libc::strftime(buf.as_mut_ptr().cast(), buf.len(), c"%Y-%m-%d %H:%M".as_ptr(), &tm);
        if n == 0 {
            return secs.to_string();
        }
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn values_are_toml_or_text() {
        assert_eq!(super::value("true"), toml::Value::Boolean(true));
        assert_eq!(super::value("12"), toml::Value::Integer(12));
        assert_eq!(super::value("nord"), toml::Value::String("nord".into()));
        assert_eq!(super::value("\"a b\""), toml::Value::String("a b".into()));
    }
}
