//! Tests against a real Firefox: a copy of the installed one, with a profile of its own.
//!
//! `cargo test --release --test browser` runs all groups, `... -- links stop` only those named.
//! Up to three run at the same time, each in a Firefox of its own.
//! `... -- play` takes steps by hand instead. Leave the computer alone while the tests run: some
//! groups bring windows to the front, and `away` goes to another desktop of Windows and back.

mod lab;
mod server;

use std::sync::Mutex;
use std::time::{Duration, Instant};

use lab::{marks, other_program, press, until, use_hands, Client, Desktop, Key, Lab, Window};
use serde_json::{json, Value};
use server::Server;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};

struct Kit<'a> {
    lab: &'a Lab,
    server: &'a Server,
    client: Client,
    /// The window that must stay in front.
    users: Option<Window>,
    checks: usize,
    failed: Vec<String>,
    /// What to print once the group is through.
    log: String,
}

impl Kit<'_> {
    fn url(&self, page: &str) -> String {
        self.server.url(page)
    }

    fn expect(&mut self, name: &str, ok: bool, got: &str) {
        self.checks += 1;
        if ok {
            self.log += &format!("  ok    {name}\n");
        } else {
            self.log += &format!("  FAIL  {name}\n        got: {}\n", got.trim().replace('\n', "\n             "));
            self.failed.push(name.into());
        }
        if let Some(users) = self.users.clone().filter(|w| !until(Duration::from_millis(500), || w.is_in_front())) {
            self.log += &format!("  FAIL  the user's window lost the front to {:?}\n", Window::in_front().title);
            self.failed.push(format!("the front after: {name}"));
            users.to_front();
        }
    }

    /// Runs steps and looks for texts in the answer. One that starts with `!` must not be there.
    fn check(&mut self, name: &str, steps: Value, wants: &[&str]) -> String {
        let start = Instant::now();
        let got = self.client.steps(steps);
        let ok = wants.iter().all(|want| match want.strip_prefix('!') {
            Some(unwanted) => !got.contains(unwanted),
            None => got.contains(want),
        });
        self.expect(&format!("{name} ({:.1} s)", start.elapsed().as_secs_f32()), ok, &got);
        got
    }

    /// The same, and it must not take longer than some seconds.
    fn check_within(&mut self, seconds: f32, name: &str, steps: Value, wants: &[&str]) {
        let start = Instant::now();
        self.check(name, steps, wants);
        let took = start.elapsed().as_secs_f32();
        if took > seconds {
            self.expect(&format!("{name}: no longer than {seconds} s"), false, &format!("{took:.1} s"));
        }
    }

    /// Fills many fields in one call, and looks for each in what the page then says it holds.
    fn fill_all(&mut self, fields: &[(&str, Value, &str)], says: &str) -> String {
        let fills = fields.iter().map(|(name, value, _)| json!(["fill", name, value, { "maybe": true }]));
        let got = self.client.steps(fills.chain([json!(["click", "Dump"]), json!(["read", says])]).collect());
        fields.iter().for_each(|(name, _, want)| self.expect(name, got.contains(want), &got));
        got
    }

    /// Runs steps while the user presses something, a while after it shows.
    fn meanwhile(&self, steps: Value, after: u64, key: Key) -> (String, Duration) {
        std::thread::scope(|s| {
            let work = s.spawn(|| self.client.steps(steps));
            std::thread::sleep(Duration::from_millis(after));
            let start = Instant::now();
            press(&self.client, key);
            (work.join().unwrap(), start.elapsed())
        })
    }

    /// Steps that must bring up the card, and what comes of an answer to it.
    fn asks(&mut self, name: &str, steps: Value, key: Key, wants: &[&str]) {
        let (got, took) = self.meanwhile(steps, 900, key);
        let ok = wants.iter().all(|want| want.strip_prefix('!').map_or_else(|| got.contains(want), |not| !got.contains(not)));
        self.expect(name, ok && took < Duration::from_secs(6), &format!("{took:?} {got}"));
    }

    fn agents(&self) -> Vec<Window> {
        self.lab.windows().into_iter().filter(|w| w.agent.is_some()).collect()
    }
}

fn reading(k: &mut Kit) {
    k.check("a PDF, as soon as it opens", json!([["go", k.url("report.pdf")], "see"]), &["first words of the report"]);
    k.check("a page", json!([["go", k.url("plain.html")]]), &["page: Plain — http://127.0.0.1", "link \"Again\"", "nothing special"]);
    k.check("only lines that match", json!([["see", "Again"]]), &["Again", "!special"]);
    k.check("plain text", json!([["go", k.url("text")], ["read"]]), &["plain words", "second line"]);
    k.check("frames", json!([["go", k.url("frames.html")], ["wait", "frame other|Field other", 5], ["read"]]), &["Outer", "Rated 4.5 out of 5", "Field same", "Field other"]);
    k.check("a frame of another site", json!([["fill", "input:Field other", "Bo"], ["select", "Pick other", "two"], ["click", "Press other"], ["read", "got"]]), &["frame other got Bo two"]);
    k.check("a frame far below", json!([["wait", "Field far", 5], ["fill", "input:Field far", "Li"], ["click", "Press far"], ["read", "got"]]), &["frame far got Li one"]);
    k.check("inside a closed shadow root", json!([["fill", "Shadow name", "Al"], ["click", "Shadow press"], ["read", "shadow"]]), &["shadow says Al"]);
    k.check("a long page in parts", json!([["go", k.url("lots.html")], ["read", {"max": 500}]]), &["more characters: pass a pattern"]);
    k.check_within(5.0, "far down a long page", json!([["click", "link:link 3990"], "url"]), &["lots.html#3990"]);
    k.check("addresses", json!([["go", k.url("links.html")], ["links", "Quick"]]), &["Quick link | http://127.0.0.1", "plain.html", "!Slow"]);
    k.check("the toolbars of Firefox", json!([["see", {"browser": true}]]), &["button \"Reload\""]);
    let file = std::env::temp_dir().join("lazydog-test.jpg");
    k.check("a picture", json!([["shot", {"marks": true}], ["shot", "Quick link", {"file": file}]]), &["<picture>", "saved as"]);
    k.expect("the picture is there", std::fs::remove_file(&file).is_ok(), "no file");
}

fn links(k: &mut Kit) {
    let go = json!(["go", k.url("links.html")]);
    k.check("a slow page is waited for, then read", json!([go, ["click", "Slow link"], ["read"]]), &["slow page here", "!old words"]);
    k.check("a slow page after Enter", json!([go, ["fill", "Question", "x", {"enter": true}], "url"]), &["/slow?q=x"]);
    k.check("back to it, forward, back", json!([["go", k.url("links.html")], ["click", "Quick link"], "back", ["read"], "forward", ["read"], "back", "url"]), &["old words", "Plain page", "links.html"]);
    k.server.forget();
    k.check("reload right after", json!([go, "reload"]), &["reload"]);
    k.expect("reload asks again", k.server.asked_for("/links.html") == 2, &k.server.asked_for("/links.html").to_string());
    k.server.forget();
    k.check("a download by address", json!([["go", k.url("get")]]), &["download"]);
    k.expect("it is loaded once", k.server.asked_for("/get") == 1, &k.server.asked_for("/get").to_string());
    k.check_within(9.0, "a page that never ends", json!([["go", k.url("never")], ["click", "Early"]]), &["clicked button \"Early\"", "still loading"]);
    k.check("a page that is out of view at first", json!([["go", k.url("shy.html")]]), &["button \"Buy a ticket\"", "!nothing to read"]);
    k.check("a page stuck in a script is told",json!([["go", k.url("stuck.html")], ["click", "Submit"]]), &["is stuck in a script", "!nothing changed"]);
    k.check("the next step waits for its end", json!([["fill", "Name", "Bo"], ["read", "order"]]), &["filled input", "order 1 placed"]);
    k.check_within(3.0, "a page of Firefox itself", json!([["go", "about:config"], ["read"]]), &["Proceed with Caution"]);
    k.check("no address", json!([["go", "two words"]]), &["is no address"]);
    k.check("a new tab, and the first again", json!([go, ["open", k.url("chat.html")], ["tab", "Links"], "url", ["tab", "(3) Chat"], "url", ["tab", "[new]"], "close", "url"]), &["links.html", "chat.html", "closed the tab"]);
    k.check("a site that fetches its content by itself", json!([["go", k.url("soft.html")], ["click", "Issues"], ["read"]]), &["the list of issues", "!the code"]);
    k.check("and has a field only then", json!([["go", k.url("soft.html")], ["click", "Issues", {"invoke": true}], ["fill", "Search issues", "x"]]), &["filled input"]);
    k.check("to a place on the page", json!([go, ["click", "Same page"], "url"]), &["#here"]);
}

fn clicks(k: &mut Kit) {
    let go = json!(["go", k.url("links.html")]);
    k.check("in nested boxes", json!([go, ["click", "In box"], "url", ["click", "Nested"], "url", ["click", "Sideways"], "url"]), &["hit boxed", "hit nested", "hit sideways"]);
    k.check("a link over two lines", json!([go, ["click", "a link that wraps"], "url"]), &["hit wrapped"]);
    k.check("a moving button", json!([["click", "Moving"], "url"]), &["hit caught"]);
    k.check("odd buttons", json!([["click", "Skip nav"], "url", ["click", "Ghost"], "url", ["click", "Close panel"], "url", ["click", "Svg button"], "url", ["click", "A cat"], "url"]), &["hit off", "hit ghost", "hit icon", "hit svg", "hit cat"]);
    k.check("a disabled button", json!([["click", "Dead"]]), &["is disabled"]);
    k.check("a closed part", json!([["click", "More info"], ["read", "inner"]]), &["inner info"]);
    k.check("no name", json!([["click", ""]]), &["not an empty text"]);
    k.check("something that is not there", json!([["click", "Quick lunk"]]), &["not on the page"]);
    let got = k.client.steps(json!([["fill", "Quick lunk", "words ".repeat(1500)]]));
    k.expect("a long step is not repeated as a whole", got.contains("STOPPED") && got.len() < 1500, &got);
    k.check("a sentence with the word in it", json!([["go", k.url("words.html")], ["click", "close"]]), &["Only a text mentions it", "\"text:close\"", "!clicked"]);
    k.check("the start of a long text", json!([["click", "The whole story"], "url"]), &["page: story"]);
    k.check("a control by its kind", json!([["fill", "slider", 7], "url", ["click", "list"], "url"]), &["page: volume 7", "page: list view"]);
    k.check("under a cover", json!([["go", k.url("cover.html")], ["click", "Save"], ["fill", "Name", "Bo"], ["see", "Name"], "url"]), &["lies under", "value=\"Bo\"", "hits save", "!COVER"]);
    k.check("once the cover is gone", json!([["click", "Accept cookies"], ["click", "Low"], "url"]), &["low", "!COVER"]);
    k.check("beside bars that stay", json!([["go", k.url("sticky.html")], ["click", "Row 40 open"], ["click", "Row 3 open"], ["click", "Row 79 open"], "url"]), &["hits row40,row3,row79 "]);
    k.check("single clicks stay single", json!([["go", k.url("count.html")], ["click", "Plus"], ["click", "Plus"], ["read", "clicks"]]), &["clicks 2 doubles 0"]);
    k.check("double click", json!([["click", "Plus", {"count": 2}], ["read", "clicks"]]), &["clicks 4 doubles 1"]);
    k.check("right click", json!([["click", "Right", {"button": "right"}], ["read", "right"]]), &["right click"]);
    k.check("a hover menu", json!([["go", k.url("kit.html")], ["hover", "Products"], ["click", "Beta item"], "url"]), &["#beta"]);
    k.check("a menu of a page that listens late", json!([["go", k.url("menus.html")], ["click", "Late menu"], ["read"], "url"]), &["late is open", "page: late 1 "]);
    k.check("a menu that opens for the pointer", json!([["click", "Touchy menu"], ["sleep", 0.2], ["read"]]), &["by pointing at it", "touchy is open"]);
    k.check_within(3.0, "a menu that never opens", json!([["click", "Dead menu"]]), &["stays closed"]);
    k.check("a menu that closes without the focus", json!([["click", "Shy menu"], ["sleep", 0.2], ["click", "Shy item"], ["read"]]), &["item picked"]);
    k.check("a line on a board", json!([["shot", "Board"], ["mouse", 50, 50, 150, 100], ["read"]]), &["line 100,50"]);
    k.check("a point of a picture", json!([["go", k.url("widgets.html")], ["shot", "Fancy"], ["mouse", -5, 5]]), &["not on the picture"]);
    let near = |place: &str| json!([["click", "Add to playlist", {"near": place}], "url"]);
    k.check("near a row", json!([["go", k.url("near.html")]]), &["Near"]);
    k.check("near a row out of view", near("Beta"), &["hit Beta "]);
    k.check("near a row in a table", json!([["click", "Edit", {"near": "Milk"}], "url"]), &["hit Milk "]);
    k.check("near a heading", json!([["fill", "City", "Rom", {"near": "Shipping"}], "url"]), &["shipping Rom"]);
}

fn fields(k: &mut Kit) {
    k.check("the page of fields", json!([["go", k.url("fields.html")]]), &["Fields"]);
    let values = [
        ("Number", json!(12.5), "number=12.5;"),
        ("Month", json!("2026-03"), "month=2026-03;"),
        ("Week", json!("2026-W07"), "week=2026-W07;"),
        ("Birthday", json!("1999-12-31"), "birthday=1999-12-31;"),
        ("When", json!("2026-03-04T14:30"), "when=2026-03-04T14:30;"),
        ("Clock", json!("07:05"), "clock=07:05;"),
        ("Colour", json!("#ff8800"), "colour=#ff8800;"),
        ("City", json!("Paris"), "city=Paris;"),
        ("Range", json!(70), "range=70;"),
        ("Phone", json!("5551234567"), "phone=555 123 456 7;"),
        ("Upper", json!("loud"), "upper=LOUD;"),
        ("Area", json!("one\ntwo"), "area=one|two;"),
        ("Rich", json!("فيروز €"), "rich=فيروز €"),
        ("Many", json!(["green", "pink"]), "many=green+pink;"),
        ("Grouped", json!("leek"), "grouped=leek;"),
        ("Long list", json!("Item 211"), "long=Item 211;"),
        ("Agree to terms", json!(true), "terms=true;"),
        ("Plan B", json!(true), "plan_b=true;"),
        ("Hidden tick", json!(true), "hidden=true;"),
        ("Dark mode", json!(true), "dark=true;"),
        ("Custom box", json!(true), "custom=true;"),
    ];
    k.fill_all(&values, "number=");
    k.check("what shows something else says so", json!([["fill", "Short", "abcdefgh"], ["fill", "Steps", 40], ["fill", "Digits", "a1b2"]]), &["which shows \"abcde\"", "which shows \"50\"", "which shows \"12\""]);
    k.check("a field that refuses", json!([["fill", "Stubborn", "new"]]), &["does not take \"new\""]);
    k.check("a tick that refuses", json!([["fill", "Veto", true]]), &["did not change"]);
    k.check("a locked field", json!([["fill", "Locked", "x"]]), &["STOPPED"]);
    k.check("no passwords, filled", json!([["fill", "Secret", "abc"]]), &["password field"]);
    k.check("no passwords, typed", json!([["click", "Secret"], ["type", "abc"]]), &["password field"]);
    k.check("several at once", json!([["form", {"City": "Parma", "Birthday": "2000-02-29", "Agree to terms": false}], ["click", "Dump"], ["read", "number="]]), &["city=Parma;", "birthday=2000-02-29;", "terms=false;"]);
    k.check("typing", json!([["fill", "Area", ""], ["click", "Area"], ["type", "Hello wörld"], ["key", "Enter"], ["type", "😀"], ["click", "Dump"], ["read", "number="]]), &["area=Hello wörld|😀;"]);

    k.check("a list that the page swaps", json!([["go", k.url("lists.html?swaps=1")], ["select", "Sort", "Low to High"], ["read", "sorted"]]), &["sorted Low to High"]);
    k.check("a list that is swapped for ever", json!([["go", k.url("lists.html?swaps=99")], ["select", "Sort", "Low to High"]]), &["still shows", "!selected"]);
    k.check("a list that leads on", json!([["select", "Leads on", "There"], "url"]), &["plain.html?There"]);
    k.check("a field that the page swaps", json!([["go", k.url("lists.html?find=20")], ["fill", "Find", "cats"], ["read", "found"]]), &["found cats"]);
    k.check("a field that the page swaps later", json!([["go", k.url("lists.html?find=80")], ["fill", "Find", "dogs"], ["read", "found"]]), &["again: the page had put a new one", "found dogs"]);
    k.check("the same as the last step", json!([["go", k.url("lists.html?find=80")], ["fill", "Find", "dogs"]]), &["again: the page had put a new one", "value=\"dogs\""]);
    k.check("a list that the page builds", json!([["go", k.url("widgets.html")], ["click", "Fancy"], ["click", "option:Green"], ["read", "Green"]]), &["Green"]);
    k.check("a suggestion", json!([["fill", "Suggest", "Lyon"], ["click", "Lyon city"], ["see", "Suggest"]]), &["value=\"Lyon city\""]);
}

/// Boxes for rich text.
fn editors(k: &mut Kit) {
    let seen = [
        "input #bare", "input #old (value=\"old words\")", "input \"Named\" (value=\"first part\\n• second\")", "input \"Notes\" (its text follows)", "link \"the plan\"", "and more",
        "input \"Whole page\" (value=\"typed before\")", "input \"Mail\" (value=\"typed before\")", "!input #plain", "!option",
        "input \"Without a size\" (code editor)", "input \"Thin\" (code editor)",
    ];
    k.check("boxes for rich text are listed", json!([["go", k.url("editors.html")], ["see", {"all": true}]]), &seen);
    k.check("editors that draw their text are in view", json!(["see"]), &["input \"Without a size\"", "input \"Thin\""]);
    let texts = [
        ("#bare", json!("one\ntwo 😀 é"), "bare=one|two 😀 é;"),
        ("old words", json!("new words"), "old=new words;"),
        ("Named", json!("third\nfourth"), "named=third|fourth;"),
        ("Notes", json!("all new"), "notes=all new;"),
        ("#chat", json!("line 1\nline 2"), "chat=line 1|line 2;"),
        ("Code", json!("if x {\n  y()\n}"), "code=if x {|y()|};"),
        ("Without a size", json!("if x {\n  y()\n}"), "sizeless=if x {|y()|};"),
        ("Thin", json!("xs = [\n  1\n]"), "thin=xs = [|1|];"),
        ("Whole page", json!("typed after 👍🏽"), "whole=typed after 👍🏽;"),
        ("Mail", json!("Dear all,\nbye"), "mail=Dear all,|bye;"),
        ("Search", json!("cats"), "search=cats; picked=false;"),
    ];
    let got = k.fill_all(&texts, "search=");
    k.expect("none is said to show something else", !got.contains("which shows"), &got);
    k.check("a box that only takes the focus", json!([["fill", "a box that only", "x"]]), &["STOPPED"]);
    k.check("a text is no answer to a radio button", json!([["fill", "radio:Search", "cats"]]), &["takes true or false"]);
    k.check("typing emoji", json!([["click", "#bare"], ["key", "Ctrl+End"], ["type", " A👨‍👩‍👧B"], ["click", "Dump"], ["read", "search="]]), &["bare=one|two 😀 é A👨‍👩‍👧B;"]);
    k.check("Enter sends in a chat", json!([["click", "#chat"], ["key", "Ctrl+End"], ["type", "!\n"], ["read", "sent"]]), &["line 2!/"]);
}

fn drags(k: &mut Kit) {
    let file = std::env::temp_dir().join("lazydog-test.txt");
    std::fs::write(&file, "a test").unwrap();
    k.check("drag and drop", json!([["go", k.url("kit.html")], ["drag", "text:Drag me", "text:Drop zone"], ["read", "got"]]), &["got payload"]);
    k.check("a file onto a drop zone", json!([["upload", "text:Drop zone", file], ["read", "got"]]), &["got file lazydog-test.txt"]);
    k.check("a file onto a field", json!([["upload", "Pick", file], ["read", "picked"]]), &["picked lazydog-test.txt"]);
    k.check("a file through a button", json!([["upload", "Choose a file", file], ["read", "picked by"]]), &["picked by button lazydog-test.txt"]);
    k.check("a list to sort", json!([["go", k.url("widgets.html")], ["drag", "text:Uno", "text:Quattro"], ["read", "order"]]), &["order Due,Tre,", "Uno"]);
    let _ = std::fs::remove_file(&file);
}

/// What fades in and out, and what goes away before the pointer gets there.
fn fading(k: &mut Kit) {
    k.check("a box that fades in", json!([["go", k.url("fading.html")], ["click", "Open box"]]), &["words of the box", "button \"Close box\""]);
    k.check("what lies under it", json!([["click", "Behind"]]), &["lies under \"words of the box\""]);
    k.check("it fades out", json!([["click", "Close box"]]), &["- words of the box"]);
    k.check("and is gone", json!(["see"]), &["Behind", "!words of the box"]);
    k.check("a tooltip that takes no pointer", json!([["hover", "Tipped"]]), &["words of the tip"]);
    k.check("a box after a tooltip", json!([["click", "Open box"], ["click", "Close box"]]), &["clicked button \"Close box\"", "!+ words of the box"]);
    let flash = json!([["click", "Flash"], ["click", "Short lived"]]);
    (0..12).for_each(|_| drop(k.client.steps(flash.clone())));
    k.check("no click where a button was", json!([["read", "late"]]), &["at most a moment late"]);
}

fn dialogs(k: &mut Kit) {
    let go = json!(["go", k.url("dialogs.html")]);
    k.check("an alert is told", json!([go, ["click", "Alert me"]]), &["asks something over the page", "hello alert"]);
    k.check("nothing behind it is clicked", json!([["click", "Confirm me"]]), &["waits for an answer", "hello alert", "press \"OK\"", "!clicked"]);
    k.check("nor typed", json!([["type", "a b"]]), &["waits for an answer", "!typed"]);
    k.check("an alert is closed", json!([["click", "button:OK"], ["read"]]), &["alert closed", "!hello alert"]);
    k.check("yes and no", json!([["click", "Confirm me"], ["click", "button:Cancel"], ["read", "confirm"], ["click", "Confirm me"], ["click", "button:OK"], ["read", "confirm"]]), &["confirm false", "confirm true"]);
    k.check("a question with a field", json!([["click", "Prompt me"], ["wait", "your name", 3], ["fill", "field:", "Max"], ["click", "button:OK"], ["read", "prompt"]]), &["prompt Max"]);
    k.check_within(3.0, "a sign-in is told", json!([["go", k.url("auth?1")]]), &["asks something", "button \"Cancel\""]);
    k.check("a sign-in is cancelled", json!([["click", "button:Cancel"], ["read"]]), &["need login"]);
    k.check("a sign-in is answered", json!([["go", k.url("auth?2")], ["fill", "input:Username", "me"], ["click", "button:Sign in"], ["read"]]), &["inside"]);
    k.check("a pop-up", json!([go, ["click", "Popup window"], ["use", "new"], ["see"], "close", "url"]), &["a new window opened", "Plain page", "closed the window", "dialogs.html"]);
    k.check("a download is told", json!([["click", "Download it"]]), &["download"]);
    k.check("a question of Firefox is told", json!([["click", "Where am I"]]), &["Firefox asks the user", "access your location"]);
    k.check("a question of Firefox is answered", json!([["click", "button:Block", {"browser": true}], ["read", "found"]]), &["not found: User denied"]);
    k.check("a dialog of the page", json!([["click", "Open modal"], ["click", "Close modal"], ["read", "modal"]]), &["modal closed"]);
    k.check("a link in a new tab", json!([["click", "Blank link"], "url", "tabs"]), &["opened a new tab", "plain.html", "1. ", "2. "]);
    k.check("closed again", json!(["close", "url"]), &["closed the tab", "dialogs.html", "!opened a new tab"]);
    k.check("full screen is told", json!([["click", "Full screen"], ["sleep", 1]]), &["covers the user's whole screen"]);
    k.check("and back", json!([["click", "Open modal"], ["click", "Close modal"], ["key", "Escape"], ["read", "modal"]]), &["modal closed"]);
    k.check("a page that asks before it is left", json!([["click", "Arm leaving"], ["go", k.url("plain.html")]]), &["asks something over the page", "button \"Leave page\""]);
    k.check("it is left", json!([["click", "button:Leave page"], ["wait", "Plain page", 5], "url"]), &["plain.html"]);
    k.check("dialogs of Windows do not stay", json!([go, ["key", "Ctrl+O"]]), &["came up and was closed again"]);
    k.check("nor those of a file field", json!([["go", k.url("kit.html")], ["fill", "Keys", "a"], ["click", "Pick"]]), &["came up and was closed again"]);
}

fn windows(k: &mut Kit) {
    for maximized in [false, true] {
        k.lab.start(&k.url("user.html"), maximized);
        let users = k.lab.users();
        k.check("a window opens", json!([["go", k.url("plain.html")]]), &["opened Claude's own window"]);
        k.expect("only Claude's own is marked", k.agents().len() == 1 && k.lab.windows().len() == 2, &format!("{:?}", k.lab.windows()));
        k.check("it closes", json!([["done", "close"]]), &["done"]);
        k.expect("the user's window is as it was", until(Duration::from_secs(2), || k.lab.windows() == [users.now()]) && users.now().rect == users.rect, &format!("{users:?} {:?}", k.lab.windows()));
    }
    k.check("two windows", json!([["go", k.url("plain.html")], "windows"]), &["(Claude's own)", "Plain — Mozilla Firefox"]);
    k.agents()[0].minimize();
    k.check("works on when minimized by the user", json!([["click", "Again"], "url"]), &["plain.html?2"]);
    let window = k.agents().remove(0);
    let closing = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(1));
        window.close();
    });
    k.check_within(4.0, "says when the user closes it", json!([["wait", "never there", 20]]), &["the window was closed"]);
    closing.join().unwrap();
    k.check("opens a new one", json!([["go", k.url("plain.html")]]), &["opened Claude's own window"]);
    k.agents()[0].close();
    until(Duration::from_secs(2), || k.agents().is_empty());
    k.check("or closed it between two calls", json!(["see"]), &["was closed", "maybe by the user"]);
    k.lab.stop();
    k.check("no Firefox", json!([["go", k.url("plain.html")]]), &["Firefox is not running"]);
    k.lab.start(&k.url("user.html"), false);
    k.check("Firefox started again", json!([["go", k.url("plain.html")], "see"]), &["opened Claude's own window", "Plain page"]);

    let gone = k.lab.client();
    let work = gone.steps(json!([["go", k.url("kit.html")], ["hover", "Products"]]));
    gone.kill();
    let whole = until(Duration::from_secs(4), || k.lab.windows().iter().all(Window::is_whole));
    k.expect("a server that dies leaves no window disabled or see-through", whole, &format!("{work}{:?}", k.lab.windows()));
    k.lab.windows().iter().filter(|w| w.title.starts_with("Kit")).for_each(Window::close);

    let users = k.lab.users();
    let steps = json!([["go", k.url("kit.html")], ["click", "Keys"], ["type", "words ".repeat(1500)], ["wait", "typed 9000 letters", 3]]);
    let got = std::thread::scope(|s| {
        let work = s.spawn(|| k.client.steps(steps));
        std::thread::sleep(Duration::from_millis(700));
        while !work.is_finished() {
            users.to_front();
            users.minimize(); // Windows then puts another window in front by itself
            std::thread::sleep(Duration::from_millis(400));
        }
        work.join().unwrap()
    });
    k.expect("a text arrives whole while the user changes windows", got.contains("there: "), &got);
    k.expect("and nowhere else", users.now().title.starts_with("User page — "), &users.now().title);

    let steps = json!([["go", k.url("links.html")], ["click", "Ghost"], ["fill", "Question", "xyz"], ["click", "Sideways"], ["click", "Skip nav"], "url"]);
    users.to_front();
    users.click_middle();
    for types in [false, true] {
        let start = Instant::now();
        let (got, typed) = std::thread::scope(|s| {
            let work = s.spawn(|| {
                std::thread::sleep(Duration::from_millis(300));
                k.client.steps(steps.clone())
            });
            let typed = use_hands(types, || if types { start.elapsed() < Duration::from_secs(4) } else { !work.is_finished() });
            (work.join().unwrap(), typed)
        });
        std::thread::sleep(Duration::from_millis(300));
        let (took, title) = (start.elapsed(), users.now().title);
        let limit = Duration::from_secs(if types { 14 } else { 5 });
        k.expect(if types { "a typing user is waited for" } else { "a moving mouse holds nothing up" }, got.contains("hit off") && took < limit, &format!("{took:?} {got}"));
        let whole = if types { title.starts_with(&format!("User page got [{}]", "a".repeat(typed))) } else { title.starts_with("User page — ") };
        k.expect("each letter lands in the user's page", whole, &format!("{typed} typed: {title}"));
    }
}

fn stop(k: &mut Kit) {
    let go = json!(["go", k.url("links.html")]);
    for (name, steps) in [("a sleep", json!([["sleep", 20], ["click", "Late"]])), ("a slow page", json!([["click", "Slow link"], ["read"]])), ("a wait", json!([["wait", "never there", 20]]))] {
        k.client.steps(json!([go]));
        let (got, took) = k.meanwhile(steps, 900, Key::Stop);
        k.expect(&format!("Stop ends {name}"), got.contains("USER PRESSED STOP") && took < Duration::from_millis(1500), &format!("{took:?} {got}"));
        k.check("the next call does nothing", json!([["click", "Late"]]), &["nothing was done"]);
        std::thread::sleep(Duration::from_millis(3300));
    }
    k.check("then it works again", json!([go]), &["Links"]);
}

/// The card that asks before Claude spends money or deletes.
fn risky(k: &mut Kit) {
    const NO: &[&str] = &["USER SAID NO", "!did "];
    let (go, read) = (json!(["go", k.url("risky.html")]), json!(["read", "did "]));
    k.asks("a no presses nothing", json!([go, ["click", "Place order"], read]), Key::No, NO);
    k.check("nothing came of it", json!([["read", "^-"]]), &["-"]);
    k.asks("a yes presses", json!([["click", "Place order"], read]), Key::Allow, &["did ordered"]);
    k.asks("an optional step does not go on after a no", json!([go, ["click", "Place order", {"maybe": true}], ["click", "Save for later"], read]), Key::No, NO);
    k.asks("a link that acts", json!([["click", "Buy now"], read]), Key::No, NO);
    k.asks("Enter in a form that pays", json!([["fill", "Name on card", "Bo", {"enter": true}], read]), Key::No, NO);
    k.asks("Enter as a key, allowed", json!([["key", "Enter"], read]), Key::Allow, &["did paid"]);
    k.asks("a point of a picture", json!([go, ["shot", "Place order"], ["mouse", 60, 30], read]), Key::No, NO);
    k.asks("in a hover menu", json!([go, ["hover", "More"], ["click", "Erase everything"], read]), Key::Allow, &["did erased"]);
    k.asks("a name in Arabic", json!([["click", "حذف"], read]), Key::Allow, &["did حذف"]);
    k.asks("the question of a page is not asked twice", json!([go, ["click", "Delete", {"near": "Bread"}], ["click", "button:Delete", {"near": "for ever"}], read]), Key::Allow, &["did deleted Bread"]);
    k.asks("but the next row is", json!([["click", "Delete", {"near": "Milk"}]]), Key::No, &["USER SAID NO", "!clicked"]);
    k.asks("a dialog that speaks of deleting", json!([go, ["click", "Clean up"], ["click", "button:OK"], read]), Key::No, NO);
    k.asks("the same, allowed", json!([["click", "button:OK"], read]), Key::Allow, &["did all gone"]);
    k.check_within(6.0, "what carries no risk is not asked", json!([go, ["click", "Save for later"], ["fill", "Search", "x", {"enter": true}], ["wait", "did searched", 2], ["click", "Buy again"], "url"]), &["did searched", "plain.html?buy"]);
    k.asks("no more questions", json!([go, ["click", "Place order"], ["click", "Delete", {"near": "Eggs"}], ["click", "Place order"], read]), Key::Always, &["did ordered"]);
    k.expect("the shield turns them on again", press(&k.client, Key::Shield), "no shield");
    std::thread::sleep(Duration::from_millis(200));
    k.asks("then it asks", json!([go, ["click", "Place order"]]), Key::No, NO);
}

/// Runs a piece of work for several agents at once, for some seconds, and counts what goes wrong.
fn together(k: &mut Kit, name: &str, agents: usize, seconds: u64, work: impl Fn(&Client, &str, usize) -> Result<(), String> + Sync) {
    let end = Instant::now() + Duration::from_secs(seconds);
    let client = &k.client;
    let done: Vec<Result<(), String>> = std::thread::scope(|s| {
        let runs: Vec<_> = (0..agents)
            .map(|i| {
                let work = &work;
                s.spawn(move || {
                    let agent = format!("agent {i}");
                    let done: Vec<_> = (0..).take_while(|_| Instant::now() < end).map(|round| work(client, &agent, round)).collect();
                    client.steps_as(&agent, json!([["done", "close"]]));
                    done
                })
            })
            .collect();
        runs.into_iter().flat_map(|r| r.join().unwrap()).collect()
    });
    let wrong: Vec<&String> = done.iter().filter_map(|d| d.as_ref().err()).collect();
    k.expect(&format!("{name}: {} rounds", done.len()), wrong.is_empty() && done.len() >= agents, &format!("{} wrong, such as {:?}", wrong.len(), wrong.first()));
}

fn agents(k: &mut Kit) {
    let kit = k.url("kit.html");
    let says = |got: String, want: &str| if got.contains(want) { Ok(()) } else { Err(got) };
    together(k, "eighteen agents open a window each", 18, 1, |client, agent, _| says(client.steps_as(agent, json!([["go", kit], ["fill", "Keys", agent], ["see", "Keys"]])), &format!("value=\"{agent}\"")));
    together(k, "typing", 3, 12, |client, agent, round| {
        let text = format!("{agent} {round}");
        says(client.steps_as(agent, json!([["go", kit], ["click", "Keys"], ["type", text], ["see", "Keys"]])), &format!("value=\"{text}\""))
    });
    together(k, "hover menus", 4, 15, |client, agent, _| says(client.steps_as(agent, json!([["go", kit], ["hover", "Products"], ["click", "Beta item"], "url"])), "#beta"));
    together(k, "lists, drags and dates", 3, 15, |client, agent, round| {
        let (steps, want) = match round % 3 {
            0 => (json!([["go", kit], ["select", "Country", "Japan"], ["read", "chose"]]), "chose Japan"),
            1 => (json!([["go", kit], ["drag", "text:Drag me", "text:Drop zone"], ["read", "got"]]), "got payload"),
            _ => (json!([["go", kit], ["fill", "Day", "2026-03-04"], ["see", "Day"]]), "2026"),
        };
        says(client.steps_as(agent, steps), want)
    });
    let file = std::env::temp_dir().join("lazydog-stack.txt");
    std::fs::write(&file, "a test").unwrap();
    together(k, "files dropped on windows that cover each other", 5, 15, |client, agent, _| {
        let at = json!({"x": 40, "y": 40, "width": 1100, "height": 800});
        let steps = json!([["go", kit], ["window", at], ["upload", "text:Drop zone", file], ["read", "got"]]);
        says(client.steps_as(agent, steps), "got file lazydog-stack.txt")
    });
    let _ = std::fs::remove_file(&file);
}

/// The user goes to another desktop of Windows and comes back: before a call, while a step runs, and
/// while the card asks them.
fn away(k: &mut Kit) {
    let go = |page: &str| json!(["go", k.url(page)]);
    let (links, risky) = (go("links.html"), go("risky.html"));
    let leave = |k: &mut Kit, name: &str, steps: Value, after: u64, back: Option<Key>, wants: &[&str]| {
        let (got, hidden, waited) = std::thread::scope(|s| {
            let work = s.spawn(|| (after > 0).then(|| k.client.steps(steps.clone())));
            std::thread::sleep(Duration::from_millis(after));
            let desktop = Desktop::new();
            let work = if after > 0 { work } else { s.spawn(|| Some(k.client.steps(steps.clone()))) };
            std::thread::sleep(Duration::from_millis(1500));
            let (hidden, waited) = (marks(&k.client).is_empty(), !work.is_finished());
            drop(desktop);
            back.map(|key| press(&k.client, key));
            (work.join().unwrap().unwrap(), hidden, waited)
        });
        k.expect(&format!("{name}: nothing of Claude's shows there"), hidden, "the marks still show");
        k.expect(&format!("{name}: the call waits"), waited, &got);
        k.expect(name, wants.iter().all(|want| want.strip_prefix('!').map_or(got.contains(want), |not| !got.contains(not))), &got);
    };
    k.check("a page", json!([links]), &["Links"]);
    leave(k, "away before a call", json!([["click", "Quick link"], ["click", "Again"], "url"]), 0, None, &["(paused", "before step 1", "plain.html?2", "!STOPPED", "!PAUSED"]);
    let types = json!([links, ["click", "Question"], ["type", "words ".repeat(1500)], ["click", "Late"]]);
    leave(k, "away during a step", types, 1000, None, &["PAUSED at step 3", "may have worked or not", "They are back now", "!clicked button \"Late\""]);
    leave(k, "away during a wait", json!([links, ["wait", "never there", 6]]), 1000, None, &["(paused", "STOPPED at step 2", "is not on the page after 6 s"]);
    leave(k, "away while the card asks", json!([risky, ["click", "Place order"], ["read", "did "]]), 1500, Some(Key::Allow), &["did ordered", "!PAUSED"]);
    k.expect("the marks are back", until(Duration::from_secs(1), || !marks(&k.client).is_empty()), "no marks");
}

/// Where the user is while a group runs. That window must stay in front.
#[derive(Clone)]
enum User {
    InOtherProgram(Window),
    /// In another window of the same Firefox, which must get none of the keys.
    Beside,
    /// The group itself changes what is in front, or does not depend on it.
    Anywhere,
}

type Group = (&'static str, fn(&mut Kit));

/// A Firefox of its own, with the pages it opens.
struct Room {
    lab: Lab,
    server: Server,
}

impl Room {
    fn new(number: usize) -> Room {
        let room = Room { lab: Lab::new(number), server: Server::start() };
        room.start();
        room
    }

    fn start(&self) {
        self.lab.start(&self.server.url("user.html"), false);
    }

    /// Returns how many checks it made and which failed.
    fn run(&self, (name, group): Group, user: &User) -> (usize, Vec<String>) {
        let start = Instant::now();
        let users = match user {
            User::InOtherProgram(window) => Some(window.clone()),
            User::Beside => Some(self.lab.users()).inspect(|w| { w.to_front(); w.click_middle() }),
            User::Anywhere => None,
        };
        let mut kit = Kit { lab: &self.lab, server: &self.server, client: self.lab.client(), users, checks: 0, failed: Vec::new(), log: String::new() };
        group(&mut kit);
        let place = if let User::Beside = user {
            let title = self.lab.users().title;
            kit.expect("no key went to the user's page", title.starts_with("User page — "), &title);
            "beside:"
        } else {
            ""
        };
        kit.client.steps(json!([["done", "close"]]));
        println!("{place}{name}, {} checks in {:.0} s\n{}", kit.checks, start.elapsed().as_secs_f32(), kit.log.trim_end());
        (kit.checks, kit.failed.iter().map(|f| format!("{place}{name}: {f}")).collect())
    }
}

/// Runs lists of groups in all rooms at once. Those of one list run one after the other.
fn run(rooms: &[Room], lists: Vec<(Vec<Group>, User)>) -> Vec<(usize, Vec<String>)> {
    let (waiting, done) = (Mutex::new(lists.into_iter()), Mutex::new(Vec::new()));
    std::thread::scope(|s| {
        for room in rooms {
            let next = || waiting.lock().unwrap().next();
            let done = &done;
            s.spawn(move || {
                while let Some((groups, user)) = next() {
                    if let User::Beside = user {
                        room.start(); // they ran here before, and signed in to a page
                    }
                    groups.into_iter().for_each(|g| { let result = room.run(g, &user); done.lock().unwrap().push(result) });
                }
            });
        }
    });
    done.into_inner().unwrap()
}

/// Takes steps as lines of JSON, to try things by hand. `~/` stands for the pages of the tests.
/// The user is in another program meanwhile, or with `play beside` in the same Firefox. `play 2` runs
/// at the same time as `play`, in another Firefox.
fn play(named: &[String]) {
    let room = Room::new(named.iter().find_map(|n| n.parse().ok()).unwrap_or(1));
    let front = if named.iter().any(|n| n == "beside") { room.lab.users() } else { other_program() };
    front.to_front();
    let client = room.lab.client();
    println!("ready: a line like [[\"go\",\"~/links.html\"],\"see\"] runs, an empty one ends");
    for line in std::io::stdin().lines().map_while(Result::ok).take_while(|l| !l.is_empty()) {
        let start = Instant::now();
        match serde_json::from_str(&line.replace("~/", &room.server.url(""))) {
            Ok(steps) => println!("{}\n-- {:.2} s", client.steps(steps), start.elapsed().as_secs_f32()),
            Err(why) => println!("{why}"),
        }
    }
}

fn main() {
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let named: Vec<String> = std::env::args().skip(1).filter(|a| !a.starts_with('-')).collect();
    if named.first().is_some_and(|n| n == "play") {
        return play(&named);
    }
    let start = Instant::now();
    let wanted = |name: &str| named.is_empty() || named.iter().any(|n| n == name);
    let some = |groups: &[Group], prefix: &str| -> Vec<Group> { groups.iter().copied().filter(|g| wanted(&format!("{prefix}{}", g.0)) || !prefix.is_empty() && wanted("beside")).collect() };
    // The longest first, for the rooms to end at about the same time.
    let groups: [Group; 9] = [("risky", risky), ("clicks", clicks), ("links", links), ("dialogs", dialogs), ("fading", fading), ("fields", fields), ("reading", reading), ("editors", editors), ("drags", drags)];

    let other = other_program();
    let apart: Vec<_> = some(&groups, "").into_iter().map(|g| (vec![g], User::InOtherProgram(other.clone()))).collect();
    // Only one window can be in front, so these go one by one, next to a group that needs none.
    let beside: Vec<Group> = some(&groups, "beside:").into_iter().filter(|g| g.0 != "reading").collect();
    let free = |name, group| (some(&[(name, group)], ""), User::Anywhere);
    let mut phases = [
        apart,
        vec![(beside, User::Beside), free("agents", agents)],
        // A Firefox that starts comes to the front.
        vec![free("windows", windows), free("stop", stop)],
        vec![free("away", away)],
    ];
    phases.iter_mut().for_each(|lists| lists.retain(|(groups, _)| !groups.is_empty()));

    let count = phases.iter().map(Vec::len).max().unwrap_or(0).min(3);
    let rooms: Vec<Room> = std::thread::scope(|s| {
        let rooms: Vec<_> = (1..=count).map(|n| s.spawn(move || Room::new(n))).collect();
        rooms.into_iter().map(|r| r.join().unwrap()).collect()
    });
    let mut done = Vec::new();
    for lists in phases.into_iter().filter(|lists| !lists.is_empty()) {
        other.to_front();
        done.extend(run(&rooms, lists));
    }
    let (checks, failed): (Vec<usize>, Vec<Vec<String>>) = done.into_iter().unzip();
    let failed = failed.concat();
    println!("\n{} checks in {:.0} s, {} failed{}", checks.iter().sum::<usize>(), start.elapsed().as_secs_f32(), failed.len(), failed.iter().map(|f| format!("\n  {f}")).collect::<String>());
    std::thread::scope(|s| rooms.into_iter().for_each(|room| drop(s.spawn(move || drop(room)))));
    std::process::exit(!failed.is_empty() as i32);
}
