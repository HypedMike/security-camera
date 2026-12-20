//! Wires everything together: the camera, the detectors, Telegram, the mini
//! app and the periodic jobs. [`run`] is the program.

use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Days, Local, NaiveDate, TimeDelta};
use jpeg_encoder::{ColorType, Encoder};
use my_video::{Device, Frame};

use crate::alarms::{self, AlarmBook, Alarms};
use crate::brightness::Brightened;
use crate::clips::ClipRecorder;
use crate::commands::{Commands, Paths, Shutdown, State};
use crate::config::{self, Live};
use crate::detector::{
    BackgroundDetector, Detector, FrameDifference, NAME_BACKGROUND, NAME_DIFFERENCE,
};
use crate::edit_config::{self, Settings};
use crate::env;
use crate::livegraph::{self, Graph};
use crate::miniapp::{self, Access, Members};
use crate::monitor::Monitor;
use crate::recognize::{self, Recognition, Recognizer};
use crate::stream::{Stream, Tick};
use crate::sysinfo;
use crate::syswatch::{self, Limits, Reading};
use crate::telegram::{Bot, Chat, Files};
use crate::update;
use crate::util::{hostname, lock};
use crate::voicenotes::{Speakers, VoiceNotes};

const USAGE: &str = "usage: securitycamera [-fetch-camera]\n  -fetch-camera  list the cameras again and choose one, even if one is already saved";

/// The program: reads the settings, opens the camera and runs until it is
/// stopped (Ctrl+C) or updated through Telegram.
pub fn run() -> Result<(), String> {
    let mut fetch_camera = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-fetch-camera" | "--fetch-camera" => fetch_camera = true,
            "-h" | "-help" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => return Err(format!("unknown argument {other:?}\n{USAGE}")),
        }
    }
    sysinfo::init();

    env::load(config::ENV_FILE).map_err(|e| e.to_string())?;
    {
        let stdin = io::stdin();
        env::ensure(
            config::ENV_FILE,
            &mut stdin.lock(),
            &mut io::stdout(),
            &[
                env::Var {
                    key: "TELEGRAM_BOT_TOKEN",
                    prompt: "Telegram bot token from @BotFather",
                    validate: None,
                },
                env::Var {
                    key: "TELEGRAM_CHAT_ID",
                    prompt: "Telegram chat id",
                    validate: None,
                },
            ],
        )?;
    }
    let token = env::get("TELEGRAM_BOT_TOKEN");
    let chat_id = env::get("TELEGRAM_CHAT_ID");
    let bot = Arc::new(Bot::new(&token, &chat_id).map_err(|e| format!("{e} (set them in .env)"))?);
    let chat: Arc<dyn Chat> = bot.clone();

    let print = Printing {
        scores: env::bool("PRINT_DIFFERENCES"),
        alarms: env::bool("PRINT_ALARMS"),
    };
    if env::bool("PRINT_TELEGRAM_MESSAGES") {
        bot.add_listener(|m| println!("Telegram message from {}: {}", m.from, m.text));
    }

    let shutdown = Arc::new(Shutdown::new());
    {
        let shutdown = shutdown.clone();
        ctrlc::set_handler(move || {
            // a second Ctrl+C does not wait for the camera loop
            if shutdown.is_set() {
                std::process::exit(130);
            }
            shutdown.trigger();
        })
        .map_err(|e| format!("signal handler: {e}"))?;
    }

    // ALARM_THRESHOLD is the name the difference threshold had before there
    // were several detectors
    let background_threshold = env_threshold("BACKGROUND_THRESHOLD", config::BACKGROUND_THRESHOLD)?;
    let difference_threshold = env_threshold(
        "DIFFERENCE_THRESHOLD",
        env_threshold("ALARM_THRESHOLD", config::DIFFERENCE_THRESHOLD)?,
    )?;
    let detector_name = match env::get("DETECTOR") {
        d if d.is_empty() => config::DEFAULT_DETECTOR.to_owned(),
        d => d,
    };

    let device_id = pick_camera(fetch_camera)?;
    let monitor = Arc::new(Monitor::new(
        &device_id,
        &detector_name,
        &[
            (NAME_BACKGROUND, background_threshold),
            (NAME_DIFFERENCE, difference_threshold),
        ],
        config::ALARM_COOLDOWN,
    ));
    monitor.set_detection_frames(config::DETECTION_FRAMES);

    let names = [NAME_BACKGROUND, NAME_DIFFERENCE];
    if !names.contains(&detector_name.as_str()) {
        return Err(format!(
            "DETECTOR: unknown detector {detector_name:?}, use one of: {}",
            names.join(", ")
        ));
    }
    let detectors: Vec<Box<dyn Detector>> = {
        let (frames, ignore_a, ignore_b) = (monitor.clone(), monitor.clone(), monitor.clone());
        vec![
            Box::new(BackgroundDetector::ignoring(move || {
                ignore_a.ignore_areas()
            })),
            Box::new(
                FrameDifference::new(move || frames.detection_frames())
                    .ignoring(move || ignore_b.ignore_areas()),
            ),
        ]
    };

    // if the chosen camera can't be opened, the others are tried
    let capture = Arc::new(my_video::open_any(
        &my_video::Config {
            width: 640,
            height: 480,
            warmup_frames: 30,
            lock_exposure: env::bool("CAMERA_LOCK_EXPOSURE"),
        },
        &device_id,
    )?);
    {
        // a Weak: the camera is released when main drops it, to restart
        let weak = Arc::downgrade(&capture);
        shutdown.on_trigger(move || {
            if let Some(c) = weak.upgrade() {
                c.stop();
            }
        });
    }

    // the mini app is only served when MINI_APP_URL is set. A mistake in its
    // settings turns it off and is reported on Telegram: it must not stop the
    // camera
    let mut mini_app_url = String::new();
    let mut mini_app_access = None;
    let mut mini_app_problem = String::new();
    match miniapp::parse_url(&env::get("MINI_APP_URL")).map_err(|e| format!("MINI_APP_URL: {e}")) {
        Ok(url) if url.is_empty() => {}
        Ok(url) => match Access::new(&chat_id, Some(bot.clone() as Arc<dyn Members>)) {
            Ok(access) => {
                mini_app_url = url;
                mini_app_access = Some(access);
            }
            Err(e) => mini_app_problem = format!("The mini app is off: {e}"),
        },
        Err(e) => mini_app_problem = format!("The mini app is off: {e}"),
    }
    if !mini_app_problem.is_empty() {
        eprintln!("{mini_app_problem}");
    }

    // the live graph page is only served when LIVE_STREAM_GRAPH is set; the
    // mini app plots the same scores
    let graph = (env::bool("LIVE_STREAM_GRAPH") || !mini_app_url.is_empty())
        .then(|| Arc::new(Graph::new()));
    let mut app = None;
    if let Some(access) = mini_app_access {
        let server = miniapp::Server::new(miniapp::Options {
            token: token.clone(),
            allowed: Box::new(move |id| access.allowed(id)),
            max_age: config::MINI_APP_AUTH_MAX_AGE,
            max_viewers: config::MINI_APP_MAX_VIEWERS,
            max_stream: config::MINI_APP_MAX_STREAM,
            events: graph.clone(),
        });
        match server.listen(config::MINI_APP_ADDR) {
            Ok(_) => {
                println!(
                    "mini app listening on http://{}, public address {mini_app_url}",
                    config::MINI_APP_ADDR
                );
                app = Some(server);
            }
            Err(e) => {
                eprintln!("mini app: {e}");
                mini_app_problem = format!("The mini app is off: {e}");
                mini_app_url.clear();
            }
        }
    }
    if env::bool("LIVE_STREAM_GRAPH") {
        let graph = graph.clone().expect("made for LIVE_STREAM_GRAPH");
        livegraph::listen(graph, config::GRAPH_ADDR)
            .map_err(|e| format!("live graph on {}: {e}", config::GRAPH_ADDR))?;
        println!(
            "live graph at http://localhost:{}",
            config::GRAPH_ADDR.rsplit(':').next().unwrap_or("")
        );
    }

    let stream = Arc::new(Stream::new(config::STREAM_HISTORY));

    let mini_app = app.clone();
    if let Some(app) = app {
        // the camera frames for the mini app's video, only made while somebody watches
        let mut last: Option<Instant> = None;
        stream.add_handler(move |t| {
            if !app.wanted()
                || last.is_some_and(|l| {
                    t.mono.duration_since(l) < Duration::from_secs(1) / config::MINI_APP_FPS
                })
            {
                return;
            }
            last = Some(t.mono);
            if let Ok(jpeg) = encode_jpeg(t.frame, config::MINI_APP_JPEG_QUALITY) {
                app.push_frame(&jpeg);
            }
        });
    }

    // without the store the alarms still work, they just have no GIF
    let gifs = match gif::store::Store::new(config::GIF_DIR, config::GIF_STORAGE_LIMIT) {
        Ok(s) => Some(Arc::new(s)),
        Err(e) => {
            eprintln!("gifs: the alarm GIFs will not be saved: {e}");
            None
        }
    };

    let live = Arc::new(Live::new());

    // the saved settings (settings.json, written by /edit_config) override the
    // defaults from the constants and the .env file. A bad file is reported and
    // ignored: it must not stop the camera
    let defaults = Settings::current(&monitor, &stream, &live);
    if let Err(e) = edit_config::load_saved(config::SETTINGS_FILE, &monitor, &stream, &live, &names)
    {
        let problem = format!("The saved settings were not loaded, using the defaults: {e}");
        eprintln!("{problem}");
        let chat = chat.clone();
        thread::spawn(move || {
            if let Err(e) = chat.send_message(&problem) {
                eprintln!("settings: {e}");
            }
        });
    }

    // the mini app changes the brightness and the ignore areas the way
    // /edit_config does: the setting is applied and saved in settings.json
    if let Some(app) = mini_app {
        let (mon, stream, live, names) = (monitor.clone(), stream.clone(), live.clone(), names);
        let change = Arc::new(Mutex::new(()));
        // applies `json` over the settings and saves them all
        let save = {
            let (mon, stream, live, change) = (mon.clone(), stream.clone(), live.clone(), change);
            Arc::new(move |json: &str, what: &str| -> Result<(), String> {
                // one change at a time: each one rewrites all the settings
                let _one_at_a_time = lock(&change);
                edit_config::apply(json, &mon, &stream, &live, &names)?;
                let current = Settings::current(&mon, &stream, &live);
                edit_config::save(config::SETTINGS_FILE, &current).map_err(|e| {
                    format!(
                        "the {what} changed but is not saved ({}): {e}",
                        config::SETTINGS_FILE
                    )
                })
            })
        };
        let (get_live, set_live, set_save) = (live.clone(), live.clone(), save.clone());
        app.set_brightness(miniapp::Brightness {
            get: Box::new(move || get_live.get().brightness),
            set: Box::new(move |percent| {
                set_save(&format!(r#"{{"brightness": {percent}}}"#), "brightness")?;
                Ok(set_live.get().brightness)
            }),
        });
        let (get_mon, set_mon) = (mon.clone(), mon);
        app.set_ignore(miniapp::Ignore {
            get: Box::new(move || get_mon.ignore_areas()),
            set: Box::new(move |areas| {
                let json = serde_json::json!({ "ignore_areas": areas }).to_string();
                save(&json, "ignore areas")?;
                Ok(set_mon.ignore_areas())
            }),
        });
    }

    // every alarm is told at once; its GIF is recorded in the background and
    // sent to whoever reacts to the message
    let alarms = Arc::new(Alarms {
        chat: chat.clone(),
        book: AlarmBook::new(),
        clips: ClipRecorder::new(),
        gifs,
        recognizer: recognition_on(env::get).then(|| {
            // without the model the alarms still work, Telegram is told once
            let chat = chat.clone();
            let recognizer = Recognizer::start(config::RECOGNITION_MODEL, move |e| {
                if let Err(e) = chat.send_message(&recognition_off_message(&e)) {
                    eprintln!("object recognition: {e}");
                }
            });
            Arc::new(Recognition::new(
                recognizer,
                recognize::max_alarms(env::get),
            ))
        }),
    });
    {
        let alarms = alarms.clone();
        bot.add_reaction_listener(move |r| alarms::on_reaction(&alarms, r));
    }
    // the voice notes sent to the chat are played on the speakers, on the
    // output chosen with /speaker
    let voice_notes = voice_notes_on(env::get).then(|| {
        let files: Arc<dyn Files> = bot.clone();
        let notes = Arc::new(VoiceNotes::start(
            files,
            chat.clone(),
            Speakers::system(),
            env::get("VOICE_DEVICE").trim(),
        ));
        let queue = notes.clone();
        bot.add_voice_listener(move |v| queue.queue(v));
        notes
    });
    let state = Arc::new(State::default());
    // the language of the daily message: from .env, /language changes it
    let language = Arc::new(Mutex::new(message_language(env::get)));
    Commands::new(
        chat.clone(),
        monitor.clone(),
        stream.clone(),
        names.to_vec(),
        live.clone(),
        defaults,
        alarms.clone(),
        &mini_app_url,
        Paths {
            settings_file: config::SETTINGS_FILE.into(),
            env_file: config::ENV_FILE.into(),
            update_script: config::UPDATE_SCRIPT.into(),
            update_timeout: config::UPDATE_TIMEOUT,
        },
        language.clone(),
        shutdown.clone(),
        state.clone(),
        voice_notes,
    )
    .register(&bot);

    {
        let monitor = monitor.clone();
        stream.add_handler(move |t| monitor.frame(t.wall));
    }

    // before the detector's handler, which starts a recording with the frame
    // that set the alarm off
    {
        let (alarms, live) = (alarms.clone(), live.clone());
        stream.add_handler(move |t| {
            let v = live.get();
            alarms.clips.frame(
                t.frame,
                t.mono,
                v.hd_gif_width,
                config::ALARM_GIF_PRE,
                Duration::from_secs(1) / v.alarm_gif_fps.max(1),
            );
        });
    }

    {
        let (state, live, chat) = (state.clone(), live.clone(), chat.clone());
        stream.add_handler(move |t| {
            if !state.snap_requested.swap(false, Ordering::SeqCst) {
                return;
            }
            // encode now: the frame is only valid until this handler returns
            let jpeg = encode_jpeg(t.frame, live.get().snap_jpeg_quality);
            let caption = format!("Snapshot at {}", t.wall.format("%H:%M:%S"));
            let chat = chat.clone();
            thread::spawn(move || {
                if let Err(e) = jpeg.and_then(|j| chat.send_photo(&j, &caption)) {
                    eprintln!("snap: {e}");
                }
            });
        });
    }

    stream.add_handler(detection_handler(
        monitor.clone(),
        graph.clone(),
        alarms.clone(),
        live.clone(),
        detectors,
        print,
    ));

    {
        let (bot, stop) = (bot.clone(), shutdown.clone());
        thread::spawn(move || bot.run(stop.flag()));
    }

    {
        let (chat, monitor, stop) = (chat.clone(), monitor.clone(), shutdown.clone());
        let language = language.clone();
        let gemini = gemini_client(env::get);
        let prepared: Mutex<Option<Prepared>> = Mutex::new(None);
        thread::spawn(move || {
            dailyreport::run(
                stop.flag(),
                config::DAILY_PREFETCH_HOUR,
                config::DAILY_PREFETCH_RETRY,
                config::DAILY_REPORT_HOUR,
                // without Gemini there is nothing to ask for
                |now| {
                    let Some(client) = &gemini else { return true };
                    match prepare_daily_report(
                        &monitor,
                        now,
                        "",
                        "",
                        weather_coordinates(env::get),
                        client,
                        *lock(&language),
                    ) {
                        Ok(p) => {
                            *lock(&prepared) = Some(p);
                            true
                        }
                        Err(e) => {
                            eprintln!("daily report: {e}, trying again later");
                            false
                        }
                    }
                },
                |now| {
                    send_daily_report(
                        &*chat,
                        &monitor,
                        now,
                        "",
                        "",
                        weather_coordinates(env::get),
                        lock(&prepared).take(),
                        *lock(&language),
                    )
                },
            )
        });
    }

    {
        let (bot, stop) = (bot.clone(), shutdown.clone());
        let limits = Limits {
            disk_percent: config::DISK_ALERT_PERCENT,
            cpu_percent: config::CPU_ALERT_PERCENT,
            cpu_checks: config::CPU_ALERT_CHECKS,
            temp_c: config::TEMP_ALERT_C,
            offline_checks: config::OFFLINE_ALERT_CHECKS,
        };
        let sender = bot.clone();
        thread::spawn(move || {
            syswatch::run(
                stop.flag(),
                config::SYSTEM_CHECK_INTERVAL,
                limits,
                || Reading {
                    // the disk that holds the GIFs and the .env file
                    disk: sysinfo::disk_used_percent("."),
                    cpu: sysinfo::cpu_percent(),
                    temp: sysinfo::max_temperature(),
                    online: bot.reachable(),
                },
                |text| sender.send_message(text),
            )
        });
    }

    if !mini_app_url.is_empty() {
        // the menu button of the private chats with the bot, which is where the
        // mini app opens from when TELEGRAM_CHAT_ID is a group
        let (bot, url) = (bot.clone(), mini_app_url.clone());
        thread::spawn(move || {
            if let Err(e) = bot.set_menu_web_app("Camera", &url) {
                eprintln!("mini app menu button: {e}");
            }
        });
    }

    // the camera is open and the stream is about to start
    {
        let chat = chat.clone();
        thread::spawn(move || {
            if let Err(e) = chat.send_message(&format!(
                "Security camera is up and running on {}",
                hostname()
            )) {
                eprintln!("{e}");
            }
            if !mini_app_problem.is_empty()
                && let Err(e) = chat.send_message(&mini_app_problem)
            {
                eprintln!("{e}");
            }
        });
    }

    let mut source = Brightened {
        inner: capture,
        live: live.clone(),
    };
    let result = stream.run(&mut source, shutdown.flag());
    // release the camera, so a new process can open it
    drop(source);
    result?;

    if state.restart.load(Ordering::SeqCst) {
        let e = update::restart();
        return Err(format!("restart: {e}"));
    }
    Ok(())
}

/// What to print on the console for every alarm and every score.
#[derive(Clone, Copy, Default)]
pub struct Printing {
    pub alarms: bool,
    pub scores: bool,
}

/// The handler that scores every frame with the detector in use and sets off
/// the alarm. The detector in use is only touched by this handler;
/// /edit_config switches it through the monitor, and the newly chosen one
/// starts learning from scratch.
pub fn detection_handler(
    monitor: Arc<Monitor>,
    graph: Option<Arc<Graph>>,
    alarms: Arc<Alarms>,
    live: Arc<Live>,
    mut detectors: Vec<Box<dyn Detector>>,
    print: Printing,
) -> impl FnMut(&Tick) + Send + 'static {
    let mut current: Option<usize> = None;
    move |t| {
        let name = monitor.detector();
        if current.is_none_or(|i| detectors[i].name() != name) {
            let Some(i) = detectors.iter().position(|d| d.name() == name) else {
                return;
            };
            detectors[i].reset();
            current = Some(i);
        }
        let detector = &mut detectors[current.expect("set above")];
        let score = match detector.score(t.frame, t.history) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("detection: {e}");
                return;
            }
        };
        if let Some(graph) = &graph {
            graph.push(score);
        }
        let threshold = monitor.threshold_of(&name);
        if !monitor.paused() && score >= threshold && cooldown_over(&monitor, t.wall) {
            monitor.alarm(t.wall);
            if print.alarms {
                println!(
                    "{} alarm: {name} score {score:.4}",
                    t.wall.format("%H:%M:%S%.3f")
                );
            }
            alarms::start_alarm(
                &alarms,
                t.wall,
                t.mono,
                t.frame,
                &name,
                score,
                threshold,
                live.get(),
            );
        }
        // after the alarm, so the clip it starts has the score of its first frame
        alarms.clips.score(t.mono, score);
        if print.scores {
            println!("{} {name} score: {score:.4}", t.wall.format("%H:%M:%S%.3f"));
        }
    }
}

/// Whether enough time went by since the last alarm for another one.
fn cooldown_over(monitor: &Monitor, now: DateTime<Local>) -> bool {
    monitor.last_alarm().is_none_or(|last| {
        now - last > TimeDelta::from_std(monitor.cooldown()).unwrap_or(TimeDelta::MAX)
    })
}

/// Encodes a camera frame as a JPEG.
pub fn encode_jpeg(frame: &Frame, quality: u8) -> Result<Vec<u8>, String> {
    let (w, h) = (
        u16::try_from(frame.width).map_err(|e| e.to_string())?,
        u16::try_from(frame.height).map_err(|e| e.to_string())?,
    );
    let mut out = Vec::new();
    Encoder::new(&mut out, quality)
        .encode(&frame.pixels, w, h, ColorType::Rgba)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

/// What the daily message is made of, and the message itself, plain.
struct DailyFacts {
    alarms: Vec<DateTime<Local>>,
    paused: bool,
    plain: String,
}

/// Gathers what the daily message at `now` says: the alarms of the night,
/// from `NIGHT_START_HOUR` of the previous evening, whether they are paused,
/// the forecast for `coordinates` (left out if it can't be fetched after
/// `weather_attempts` tries) and the events of the day (likewise). `api` is
/// where the forecast comes from, "" for Open-Meteo; `calendar_api` is the
/// calendar API, "" for the parish website.
fn daily_facts(
    monitor: &Monitor,
    now: DateTime<Local>,
    api: &str,
    calendar_api: &str,
    (lat, lon): (f64, f64),
    weather_attempts: u32,
) -> DailyFacts {
    let pause = if cfg!(test) {
        Duration::ZERO
    } else {
        Duration::from_secs(30)
    };
    let weather = match dailyreport::fetch_weather_retrying(
        api,
        lat,
        lon,
        Duration::from_secs(15),
        weather_attempts,
        pause,
    ) {
        Ok(w) => Some(w),
        Err(e) => {
            eprintln!("daily report: {e}");
            None
        }
    };
    let events = dailyreport::fetch_events(calendar_api, now.date_naive(), Duration::from_secs(15))
        .unwrap_or_else(|e| {
            eprintln!("daily report: {e}");
            Vec::new()
        });
    let yesterday = now
        .date_naive()
        .checked_sub_days(Days::new(1))
        .unwrap_or(now.date_naive());
    let night_start = dailyreport::at_hour(yesterday, config::NIGHT_START_HOUR);
    let alarms = monitor.alarms_since(night_start);
    let paused = monitor.paused();
    let plain = dailyreport::compose(now, &alarms, paused, weather, &events);
    DailyFacts {
        alarms,
        paused,
        plain,
    }
}

/// The daily message as Gemini worded it ahead of the report, and what it
/// was made from.
pub struct Prepared {
    day: NaiveDate,
    alarms: Vec<DateTime<Local>>,
    paused: bool,
    language: dailyreport::Language,
    text: String,
}

/// Asks Gemini (`client`) to word the daily message of the day of `now`,
/// always with a joke or a pun. The other arguments are as for `send_daily_report`. Tried
/// once: the caller tries again if it fails.
pub fn prepare_daily_report(
    monitor: &Monitor,
    now: DateTime<Local>,
    api: &str,
    calendar_api: &str,
    coordinates: (f64, f64),
    client: &dailyreport::gemini::Client,
    language: dailyreport::Language,
) -> Result<Prepared, String> {
    let facts = daily_facts(monitor, now, api, calendar_api, coordinates, 1);
    let text = dailyreport::compose_ai(client, now, &facts.plain, language, AI_TIMEOUT)?;
    Ok(Prepared {
        day: now.date_naive(),
        alarms: facts.alarms,
        paused: facts.paused,
        language,
        text,
    })
}

/// Sends the daily "i'm alive" message with the alarms of the night, from
/// `NIGHT_START_HOUR` of the previous evening until now. The weather is for
/// `coordinates`; it is left out if the forecast can't be fetched. `api` is
/// where the forecast comes from, "" for Open-Meteo. The events of the day
/// come from the calendar API at `calendar_api`, "" for the parish website;
/// they are left out if they can't be fetched. On a "ponte" a second message
/// follows the report.
///
/// `prepared` is the message Gemini worded earlier. It is sent in place of
/// the plain one if there is one, it is of today and the alarms and the pause
/// are still what it was made from and it is in `language` (otherwise it
/// would be wrong or in the wrong language); with none, the plain message
/// goes out.
#[allow(clippy::too_many_arguments)]
pub fn send_daily_report(
    chat: &dyn Chat,
    monitor: &Monitor,
    now: DateTime<Local>,
    api: &str,
    calendar_api: &str,
    coordinates: (f64, f64),
    prepared: Option<Prepared>,
    language: dailyreport::Language,
) {
    let facts = daily_facts(monitor, now, api, calendar_api, coordinates, 4);
    let msg = match prepared {
        Some(p)
            if p.day == now.date_naive()
                && p.alarms == facts.alarms
                && p.paused == facts.paused
                && p.language == language =>
        {
            p.text
        }
        Some(_) => {
            eprintln!(
                "daily report: the alarms or the language changed since Gemini worded it, sending the plain message"
            );
            facts.plain
        }
        None => facts.plain,
    };
    if let Err(e) = chat.send_message(&msg) {
        eprintln!("daily report: {e}");
    }
    if dailyreport::is_ponte(now.date_naive())
        && let Err(e) = chat.send_message(dailyreport::PONTE_MESSAGE)
    {
        eprintln!("daily report: {e}");
    }
}

/// What Telegram is told when the model can't be downloaded or loaded.
fn recognition_off_message(e: &str) -> String {
    format!(
        "Object recognition is off: {}\nThe alarms still work, without saying what is seen. \
         The model is tried again at the next start.",
        e.strip_prefix("recognition: ").unwrap_or(e)
    )
}

/// Whether the objects in the alarm clips are recognised: OBJECT_RECOGNITION
/// (read with `get`), on unless it is set to a false value (0, false, no, off).
pub fn recognition_on(get: impl Fn(&str) -> String) -> bool {
    on_unless_false(&get("OBJECT_RECOGNITION"))
}

/// Whether the voice notes sent to the chat are played on the speakers:
/// VOICE_NOTES (read with `get`), on unless it is set to a false value.
pub fn voice_notes_on(get: impl Fn(&str) -> String) -> bool {
    on_unless_false(&get("VOICE_NOTES"))
}

/// Whether a setting that is on by default stays on: anything but a false
/// value (0, false, no, off).
fn on_unless_false(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "f" | "false" | "no" | "off"
    )
}

/// The language in MESSAGE_LANGUAGE (read with `get`): "en" or "it", English
/// if it is unset or not one of them.
pub fn message_language(get: impl Fn(&str) -> String) -> dailyreport::Language {
    let value = get("MESSAGE_LANGUAGE");
    if value.trim().is_empty() {
        return dailyreport::Language::default();
    }
    dailyreport::Language::parse(&value).unwrap_or_else(|| {
        eprintln!("daily report: MESSAGE_LANGUAGE {value:?} is not en or it, using English");
        dailyreport::Language::default()
    })
}

/// How long Gemini has to answer.
const AI_TIMEOUT: Duration = Duration::from_secs(60);

/// The Gemini client for GEMINI_API_KEY and GEMINI_MODEL (read with `get`),
/// `None` if they are not both set: the daily message is then not reworded.
/// The two are read from the environment or `.env` only: unlike the Telegram
/// ones they are never asked for, and nothing sent through Telegram or the
/// mini app can show or change them.
pub fn gemini_client(get: impl Fn(&str) -> String) -> Option<dailyreport::gemini::Client> {
    let (key, model) = (get("GEMINI_API_KEY"), get("GEMINI_MODEL"));
    let client = dailyreport::gemini::Client::new(&key, &model);
    if client.is_none() && !(key.trim().is_empty() && model.trim().is_empty()) {
        eprintln!(
            "daily report: GEMINI_API_KEY and GEMINI_MODEL must both be set to use Gemini, the message is not reworded"
        );
    }
    client
}

/// The coordinates in WEATHER_LATITUDE and WEATHER_LONGITUDE (read with
/// `get`), or those of Lucca if either is unset or not a valid
/// latitude/longitude.
pub fn weather_coordinates(get: impl Fn(&str) -> String) -> (f64, f64) {
    let (lat, lon) = (get("WEATHER_LATITUDE"), get("WEATHER_LONGITUDE"));
    let lucca = (config::DEFAULT_LATITUDE, config::DEFAULT_LONGITUDE);
    if lat.is_empty() && lon.is_empty() {
        return lucca;
    }
    match (lat.trim().parse::<f64>(), lon.trim().parse::<f64>()) {
        (Ok(lat), Ok(lon)) if lat.abs() <= 90.0 && lon.abs() <= 180.0 => (lat, lon),
        _ => {
            eprintln!(
                "daily report: WEATHER_LATITUDE/WEATHER_LONGITUDE are not valid coordinates, using Lucca"
            );
            lucca
        }
    }
}

/// The alarm threshold in the variable `key`, or `default` if it is not set.
fn env_threshold(key: &str, default: f64) -> Result<f64, String> {
    threshold_from(key, &env::get(key), default)
}

fn threshold_from(key: &str, value: &str, default: f64) -> Result<f64, String> {
    if value.is_empty() {
        return Ok(default);
    }
    match value.trim().parse::<f64>() {
        Ok(t) if (0.0..=1.0).contains(&t) => Ok(t),
        _ => Err(format!("{key}: {value:?} is not a number between 0 and 1")),
    }
}

/// The id of the camera to use. The choice is kept in CAMERA_ID; it is asked
/// again only when `refetch` is set, nothing is saved yet or the saved camera
/// is gone. With a single camera there is nothing to ask.
fn pick_camera(refetch: bool) -> Result<String, String> {
    let devices = my_video::devices();
    pick_from(
        &devices,
        &env::get("CAMERA_ID"),
        refetch,
        |labels| {
            env::choose(
                io::stdin(),
                &mut io::stdout(),
                "Several cameras found:",
                labels,
                config::CAMERA_CHOICE_TIMEOUT,
            )
        },
        |label| {
            // the label is saved, not the id: the driver gives a new random id to
            // every camera at every start, so a saved id never matched again
            env::save(config::ENV_FILE, "CAMERA_ID", label).map_err(|e| e.to_string())?;
            env::set("CAMERA_ID", label);
            Ok(())
        },
    )
}

fn pick_from(
    devices: &[Device],
    saved: &str,
    refetch: bool,
    choose: impl FnOnce(&[String]) -> usize,
    save: impl FnOnce(&str) -> Result<(), String>,
) -> Result<String, String> {
    match devices {
        [] => {
            // let open try the default camera and report the driver's own error
            eprintln!("no camera listed, trying the default one");
            return Ok(String::new());
        }
        [only] => return Ok(only.id.clone()),
        _ => {}
    }
    if !saved.is_empty() && !refetch {
        if let Some(d) = my_video::find(devices, saved) {
            return Ok(d.id.clone());
        }
        println!("saved camera not found, choosing again");
    }
    let labels: Vec<String> = devices.iter().map(|d| d.label.clone()).collect();
    let chosen = &devices[choose(&labels).min(devices.len() - 1)];
    save(&chosen.label)?;
    Ok(chosen.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alarms::tests::{Sent, fake_chat};
    use crate::httpd::{self, Request, Response};
    use chrono::TimeZone;
    use std::sync::Mutex;

    fn dev(id: &str, label: &str) -> Device {
        Device {
            id: id.into(),
            label: label.into(),
        }
    }

    fn pick(
        devices: &[Device],
        saved: &str,
        refetch: bool,
        answer: usize,
    ) -> (Result<String, String>, Option<String>, bool) {
        let asked = std::cell::Cell::new(false);
        let saved_label = std::cell::RefCell::new(None);
        let r = pick_from(
            devices,
            saved,
            refetch,
            |labels| {
                asked.set(true);
                assert_eq!(labels.len(), devices.len());
                answer
            },
            |label| {
                *saved_label.borrow_mut() = Some(label.to_owned());
                Ok(())
            },
        );
        (r, saved_label.into_inner(), asked.get())
    }

    #[test]
    fn no_camera_listed_tries_the_default() {
        assert_eq!(pick(&[], "", false, 0), (Ok(String::new()), None, false));
    }

    #[test]
    fn a_single_camera_is_not_asked_about() {
        assert_eq!(
            pick(&[dev("7", "Cam")], "other", false, 0),
            (Ok("7".into()), None, false)
        );
    }

    #[test]
    fn the_saved_camera_is_used_without_asking() {
        let devs = [dev("1", "A"), dev("2", "B")];
        assert_eq!(
            pick(&devs, "B", false, 0),
            (Ok("2".into()), None, false),
            "by label"
        );
        assert_eq!(
            pick(&devs, "1", false, 1),
            (Ok("1".into()), None, false),
            "by an older id"
        );
    }

    #[test]
    fn the_camera_is_asked_and_its_label_saved() {
        let devs = [dev("1", "A"), dev("2", "B")];
        assert_eq!(
            pick(&devs, "", false, 1),
            (Ok("2".into()), Some("B".into()), true),
            "nothing saved yet"
        );
        assert_eq!(
            pick(&devs, "gone", false, 0),
            (Ok("1".into()), Some("A".into()), true),
            "the saved one is gone"
        );
        assert_eq!(
            pick(&devs, "B", true, 0),
            (Ok("1".into()), Some("A".into()), true),
            "-fetch-camera"
        );
        assert_eq!(
            pick(&devs, "", false, 99).0,
            Ok("2".into()),
            "an answer out of range is the last one"
        );
    }

    #[test]
    fn a_camera_that_can_not_be_saved_is_an_error() {
        let devs = [dev("1", "A"), dev("2", "B")];
        let r = pick_from(&devs, "", false, |_| 0, |_| Err("read-only".into()));
        assert_eq!(r, Err("read-only".into()));
    }

    #[test]
    fn thresholds_come_from_the_environment() {
        assert_eq!(threshold_from("K", "", 0.5), Ok(0.5));
        assert_eq!(threshold_from("K", "0.25", 0.5), Ok(0.25));
        assert_eq!(threshold_from("K", " 1 ", 0.5), Ok(1.0));
        for bad in ["abc", "-0.1", "1.5", "NaN", "inf"] {
            let e = threshold_from("BACKGROUND_THRESHOLD", bad, 0.5).unwrap_err();
            assert!(
                e.contains("BACKGROUND_THRESHOLD") && e.contains("between 0 and 1"),
                "{bad}: {e}"
            );
        }
    }

    #[test]
    fn the_weather_is_for_lucca_unless_told_otherwise() {
        let lucca = (config::DEFAULT_LATITUDE, config::DEFAULT_LONGITUDE);
        let with = |lat: &'static str, lon: &'static str| {
            weather_coordinates(move |k| match k {
                "WEATHER_LATITUDE" => lat.into(),
                "WEATHER_LONGITUDE" => lon.into(),
                _ => String::new(),
            })
        };
        assert_eq!(with("", ""), lucca);
        assert_eq!(with("45.46", "9.19"), (45.46, 9.19));
        assert_eq!(with("-33.9", "-151.2"), (-33.9, -151.2));
        for (lat, lon) in [
            ("45.46", ""),
            ("", "9.19"),
            ("abc", "9"),
            ("91", "0"),
            ("0", "181"),
        ] {
            assert_eq!(with(lat, lon), lucca, "{lat:?} {lon:?}");
        }
    }

    #[test]
    fn frames_are_encoded_as_jpeg() {
        let frame = Frame {
            width: 16,
            height: 8,
            pixels: [200, 100, 50, 255].repeat(128),
        };
        let jpeg = encode_jpeg(&frame, 85).unwrap();
        assert_eq!(&jpeg[..2], [0xff, 0xd8]);
        assert_eq!(&jpeg[jpeg.len() - 2..], [0xff, 0xd9]);
        assert!(
            encode_jpeg(&Frame::default(), 85).is_err(),
            "an empty frame"
        );
        let smaller = encode_jpeg(
            &Frame {
                width: 64,
                height: 64,
                pixels: (0..64 * 64 * 4).map(|i| (i * 7 % 251) as u8).collect(),
            },
            10,
        )
        .unwrap();
        let bigger = encode_jpeg(
            &Frame {
                width: 64,
                height: 64,
                pixels: (0..64 * 64 * 4).map(|i| (i * 7 % 251) as u8).collect(),
            },
            95,
        )
        .unwrap();
        assert!(smaller.len() < bigger.len(), "quality counts");
    }

    #[test]
    fn the_cooldown_spaces_the_alarms() {
        let m = Monitor::new("", NAME_BACKGROUND, &[], Duration::from_secs(5));
        let now = Local::now();
        assert!(cooldown_over(&m, now), "no alarm yet");
        m.alarm(now);
        assert!(
            !cooldown_over(&m, now + TimeDelta::seconds(5)),
            "exactly the cooldown is not enough"
        );
        assert!(cooldown_over(&m, now + TimeDelta::milliseconds(5001)));
        m.set_cooldown(Duration::ZERO);
        assert!(cooldown_over(&m, now + TimeDelta::milliseconds(1)));
    }

    #[test]
    fn the_daily_report_counts_the_alarms_since_the_evening() {
        let (chat, rx) = fake_chat();
        let m = Monitor::new("", NAME_BACKGROUND, &[], Duration::from_secs(5));
        let now = Local.with_ymd_and_hms(2026, 11, 3, 9, 0, 0).unwrap();
        m.alarm(Local.with_ymd_and_hms(2026, 11, 2, 19, 59, 0).unwrap()); // before the night
        m.alarm(Local.with_ymd_and_hms(2026, 11, 3, 3, 15, 0).unwrap());
        m.set_paused(true);
        let seen = Arc::new(Mutex::new(None));
        let s = seen.clone();
        let api = httpd::spawn(
            "127.0.0.1:0",
            0,
            Arc::new(move |r: &Request| {
                *s.lock().unwrap() = Some((r.param("latitude").map(str::to_owned), r.param("longitude").map(str::to_owned)));
                Response::new(200, "application/json", r#"{"daily":{"weather_code":[0],"temperature_2m_max":[20],"temperature_2m_min":[10]}}"#)
            }),
        )
        .unwrap();
        let calendar = httpd::spawn(
            "127.0.0.1:0",
            0,
            Arc::new(|r: &Request| {
                assert_eq!(r.param("date"), Some("2026-11-03"));
                Response::new(
                    200,
                    "application/json",
                    r#"{"events":[{"title":"Messa","eventTime":"18:30","location":"Chiesa"}]}"#,
                )
            }),
        )
        .unwrap();
        send_daily_report(
            &*chat,
            &m,
            now,
            &format!("http://{api}"),
            &format!("http://{calendar}"),
            (45.5, 9.2),
            None,
            EN,
        );
        let Sent::Text(text) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("not a text")
        };
        assert!(
            text.starts_with(
                "i'm alive, tonight there has been 1 alarm, at 03:15 (alarms are paused"
            ),
            "{text}"
        );
        assert!(
            text.contains("it's gonna be a great day (10°C to 20°C)"),
            "{text}"
        );
        assert!(
            text.ends_with("Today in the calendar:\n- 18:30 Messa (Chiesa)"),
            "{text}"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            Some((Some("45.5".into()), Some("9.2".into())))
        );
    }

    #[test]
    fn a_second_message_follows_the_daily_report_on_a_ponte() {
        let (chat, rx) = fake_chat();
        let m = Monitor::new("", NAME_BACKGROUND, &[], Duration::from_secs(5));
        // Monday 7 Dec 2026: between the weekend and the Immacolata
        let ponte = Local.with_ymd_and_hms(2026, 12, 7, 9, 0, 0).unwrap();
        send_daily_report(
            &*chat,
            &m,
            ponte,
            "http://127.0.0.1:1",
            "http://127.0.0.1:1",
            (0.0, 0.0),
            None,
            EN,
        );
        let Sent::Text(first) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("not a text")
        };
        assert!(first.starts_with("i'm alive"), "{first}");
        let Sent::Text(second) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("not a text")
        };
        assert_eq!(second, "Oggi è ponte ma Michele lavora, godo");

        // an ordinary day: just the report
        let ordinary = Local.with_ymd_and_hms(2026, 11, 3, 9, 0, 0).unwrap();
        send_daily_report(
            &*chat,
            &m,
            ordinary,
            "http://127.0.0.1:1",
            "http://127.0.0.1:1",
            (0.0, 0.0),
            None,
            EN,
        );
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn the_daily_report_goes_out_without_the_weather_and_the_events() {
        let (chat, rx) = fake_chat();
        let m = Monitor::new("", NAME_BACKGROUND, &[], Duration::from_secs(5));
        send_daily_report(
            &*chat,
            &m,
            Local::now(),
            "http://127.0.0.1:1",
            "http://127.0.0.1:1",
            (0.0, 0.0),
            None,
            EN,
        );
        let Sent::Text(text) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("not a text")
        };
        assert_eq!(
            text,
            "i'm alive, tonight there have been no alarms or movement. I cannot find information about the weather today, look out of the window and touch grass to find out."
        );
    }

    /// A fake Gemini that answers `body` and keeps the path and body of the
    /// requests it got.
    fn fake_gemini(status: u16, body: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
        let seen: Arc<Mutex<Vec<String>>> = Default::default();
        let s = seen.clone();
        let api = httpd::spawn(
            "127.0.0.1:0",
            64 * 1024,
            Arc::new(move |r: &Request| {
                s.lock()
                    .unwrap()
                    .push(format!("{} {}", r.path, String::from_utf8_lossy(&r.body)));
                Response::new(status, "application/json", body)
            }),
        )
        .unwrap();
        (format!("http://{api}"), seen)
    }

    #[test]
    fn gemini_needs_both_the_key_and_the_model_from_the_environment() {
        let get = |k: &str, m: &str| {
            let (k, m) = (k.to_owned(), m.to_owned());
            move |name: &str| match name {
                "GEMINI_API_KEY" => k.clone(),
                "GEMINI_MODEL" => m.clone(),
                _ => String::new(),
            }
        };
        assert!(gemini_client(get("key", "gemini-x")).is_some());
        assert!(gemini_client(get("key", "")).is_none());
        assert!(gemini_client(get("", "gemini-x")).is_none());
        assert!(gemini_client(get("", "")).is_none());
        assert!(
            !format!("{:?}", gemini_client(get("secret-key", "m")).unwrap()).contains("secret-key")
        );
    }

    fn gemini_for(url: &str) -> dailyreport::gemini::Client {
        dailyreport::gemini::Client::new("secret-key", "models/gemini-x")
            .unwrap()
            .with_api(url)
    }

    const EN: dailyreport::Language = dailyreport::Language::English;

    const DOWN: &str = "http://127.0.0.1:1";

    fn text_of(rx: &std::sync::mpsc::Receiver<Sent>) -> String {
        let Sent::Text(text) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("not a text")
        };
        text
    }

    #[test]
    fn the_daily_report_prepared_by_gemini_is_sent_without_asking_again() {
        let (chat, rx) = fake_chat();
        let m = Monitor::new("", NAME_BACKGROUND, &[], Duration::from_secs(5));
        let (url, seen) = fake_gemini(
            200,
            r#"{"candidates":[{"content":{"parts":[{"text":"Buongiorno, "},{"text":"all quiet!"}]},"finishReason":"STOP"}]}"#,
        );
        let ai = gemini_for(&url);
        // Tuesday 3 Nov 2026, asked at 8 and sent at 9
        let (eight, nine) = (
            Local.with_ymd_and_hms(2026, 11, 3, 8, 0, 0).unwrap(),
            Local.with_ymd_and_hms(2026, 11, 3, 9, 0, 0).unwrap(),
        );
        let prepared = prepare_daily_report(&m, eight, DOWN, DOWN, (0.0, 0.0), &ai, EN).unwrap();
        send_daily_report(&*chat, &m, nine, DOWN, DOWN, (0.0, 0.0), Some(prepared), EN);
        assert_eq!(text_of(&rx), "Buongiorno, all quiet!");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "Gemini is asked once, at 8");
        let request = &seen[0];
        assert!(
            request.starts_with("/models/gemini-x:generateContent "),
            "{request}"
        );
        assert!(request.contains("Tuesday 3 November 2026"), "{request}");
        assert!(request.contains("working day"), "{request}");
        assert!(
            request.contains("i'm alive, tonight there have been no alarms"),
            "{request}"
        );
        assert!(request.contains("joke or pun"), "{request}");
        assert!(!request.contains("secret-key"), "the key is in the body");
    }

    #[test]
    fn the_joke_is_made_every_day() {
        let m = Monitor::new("", NAME_BACKGROUND, &[], Duration::from_secs(5));
        let (url, seen) = fake_gemini(
            200,
            r#"{"candidates":[{"content":{"parts":[{"text":"ok"}]}}]}"#,
        );
        // the Immacolata
        let now = Local.with_ymd_and_hms(2026, 12, 8, 8, 0, 0).unwrap();
        let ai = gemini_for(&url);
        prepare_daily_report(&m, now, DOWN, DOWN, (0.0, 0.0), &ai, EN).unwrap();
        let request = seen.lock().unwrap()[0].clone();
        assert!(request.contains("joke or pun"), "{request}");
        assert!(request.contains("a little funny"), "{request}");
        assert!(request.contains("Immacolata Concezione"), "{request}");
    }

    #[test]
    fn a_failed_gemini_request_is_an_error_to_try_again() {
        let now = Local.with_ymd_and_hms(2026, 11, 3, 8, 0, 0).unwrap();
        let broken = [
            fake_gemini(500, "boom").0,
            fake_gemini(200, "not json").0,
            fake_gemini(200, r#"{"candidates":[]}"#).0,
            fake_gemini(200, r#"{"candidates":[{"finishReason":"SAFETY"}]}"#).0,
            DOWN.to_owned(),
        ];
        for url in broken {
            let m = Monitor::new("", NAME_BACKGROUND, &[], Duration::from_secs(5));
            let ai = gemini_for(&url);
            assert!(
                prepare_daily_report(&m, now, DOWN, DOWN, (0.0, 0.0), &ai, EN).is_err(),
                "{url}"
            );
        }
    }

    #[test]
    fn the_plain_daily_report_goes_out_with_nothing_prepared() {
        // no key, or Gemini never answered: nothing was prepared
        let (chat, rx) = fake_chat();
        let m = Monitor::new("", NAME_BACKGROUND, &[], Duration::from_secs(5));
        let nine = Local.with_ymd_and_hms(2026, 11, 3, 9, 0, 0).unwrap();
        send_daily_report(&*chat, &m, nine, DOWN, DOWN, (0.0, 0.0), None, EN);
        assert!(text_of(&rx).starts_with("i'm alive, tonight there have been no alarms"));
    }

    #[test]
    fn telegram_is_told_why_recognition_is_off() {
        assert_eq!(
            recognition_off_message("recognition: download failed: timeout"),
            "Object recognition is off: download failed: timeout\n\
             The alarms still work, without saying what is seen. \
             The model is tried again at the next start."
        );
    }

    #[test]
    fn object_recognition_is_on_unless_turned_off() {
        let get = |v: &'static str| move |_: &str| v.to_owned();
        for v in ["", "1", "true", "yes"] {
            assert!(recognition_on(get(v)), "{v:?}");
        }
        for v in ["0", "false", "FALSE", " off ", "no"] {
            assert!(!recognition_on(get(v)), "{v:?}");
        }
    }

    #[test]
    fn voice_notes_are_on_unless_turned_off() {
        let only = |key: &'static str, v: &'static str| {
            move |k: &str| {
                if k == key {
                    v.to_owned()
                } else {
                    String::new()
                }
            }
        };
        assert!(voice_notes_on(only("VOICE_NOTES", "")));
        assert!(voice_notes_on(only("VOICE_NOTES", "true")));
        assert!(!voice_notes_on(only("VOICE_NOTES", "false")));
        // a separate setting from object recognition
        assert!(voice_notes_on(only("OBJECT_RECOGNITION", "false")));
    }

    #[test]
    fn the_language_is_read_from_the_environment_and_told_to_gemini() {
        use dailyreport::Language::{English, Italian};
        let get = |v: &'static str| move |_: &str| v.to_owned();
        assert_eq!(message_language(get("it")), Italian);
        assert_eq!(message_language(get("English")), English);
        assert_eq!(message_language(get("")), English);
        assert_eq!(message_language(get("klingon")), English);

        let m = Monitor::new("", NAME_BACKGROUND, &[], Duration::from_secs(5));
        let (url, seen) = fake_gemini(
            200,
            r#"{"candidates":[{"content":{"parts":[{"text":"ciao"}]}}]}"#,
        );
        let ai = gemini_for(&url);
        let eight = Local.with_ymd_and_hms(2026, 11, 3, 8, 0, 0).unwrap();
        let nine = Local.with_ymd_and_hms(2026, 11, 3, 9, 0, 0).unwrap();
        let p = prepare_daily_report(&m, eight, DOWN, DOWN, (0.0, 0.0), &ai, Italian).unwrap();
        assert!(seen.lock().unwrap()[0].contains("Write in Italian,"));

        // /language changed it after the request: the message is in the old one
        let (chat, rx) = fake_chat();
        send_daily_report(&*chat, &m, nine, DOWN, DOWN, (0.0, 0.0), Some(p), English);
        assert!(text_of(&rx).starts_with("i'm alive"));
    }

    #[test]
    fn a_prepared_message_that_is_out_of_date_is_not_sent() {
        let (url, _) = fake_gemini(
            200,
            r#"{"candidates":[{"content":{"parts":[{"text":"worded"}]}}]}"#,
        );
        let ai = gemini_for(&url);
        let eight = Local.with_ymd_and_hms(2026, 11, 3, 8, 0, 0).unwrap();
        let nine = Local.with_ymd_and_hms(2026, 11, 3, 9, 0, 0).unwrap();
        let prepare =
            |m: &Monitor| prepare_daily_report(m, eight, DOWN, DOWN, (0.0, 0.0), &ai, EN).unwrap();
        let plain = |m: &Monitor, now, p| {
            let (chat, rx) = fake_chat();
            send_daily_report(&*chat, m, now, DOWN, DOWN, (0.0, 0.0), Some(p), EN);
            text_of(&rx)
        };

        // an alarm between 8 and 9
        let m = Monitor::new("", NAME_BACKGROUND, &[], Duration::from_secs(5));
        let p = prepare(&m);
        m.alarm(Local.with_ymd_and_hms(2026, 11, 3, 8, 30, 0).unwrap());
        let text = plain(&m, nine, p);
        assert!(text.contains("there has been 1 alarm, at 08:30"), "{text}");

        // the alarms were paused in the meantime
        let m = Monitor::new("", NAME_BACKGROUND, &[], Duration::from_secs(5));
        let p = prepare(&m);
        m.set_paused(true);
        assert!(plain(&m, nine, p).contains("alarms are paused"));

        // a message of another day
        let m = Monitor::new("", NAME_BACKGROUND, &[], Duration::from_secs(5));
        let p = prepare(&m);
        let next_day = Local.with_ymd_and_hms(2026, 11, 4, 9, 0, 0).unwrap();
        assert!(plain(&m, next_day, p).starts_with("i'm alive"));
    }

    // ---- the whole path from the camera to the chat, with a scripted camera ----

    use crate::alarms::tests::{FakeChat, temp_dir};
    use crate::stream::Source;
    use gif::store::Store;
    use std::collections::VecDeque;
    use std::sync::mpsc::Receiver;

    const W: usize = 160;
    const H: usize = 120;

    /// A still room with a little texture, and a bright 40x40 block at `block`.
    fn scene(block: Option<usize>) -> Frame {
        let mut pixels = Vec::with_capacity(W * H * 4);
        for y in 0..H {
            for x in 0..W {
                let mut v = 90 + ((x * 3 + y * 5) % 20) as u8;
                if let Some(bx) = block
                    && (bx..bx + 40).contains(&x)
                    && (40..80).contains(&y)
                {
                    v = 250;
                }
                pixels.extend_from_slice(&[v, v, v, 255]);
            }
        }
        Frame {
            width: W as u32,
            height: H as u32,
            pixels,
        }
    }

    /// A camera that plays `frames`, one every `delay`, and then fails.
    struct Scripted {
        frames: VecDeque<Frame>,
        delay: Duration,
    }

    impl Source for Scripted {
        fn read(&mut self, frame: &mut Frame) -> Result<(), String> {
            thread::sleep(self.delay);
            *frame = self.frames.pop_front().ok_or("the script is over")?;
            Ok(())
        }
    }

    struct Rig {
        stream: Stream,
        monitor: Arc<Monitor>,
        alarms: Arc<Alarms>,
        rx: Receiver<Sent>,
        jumping: bool,
    }

    /// The pieces `run` wires together, with `detector` in use.
    fn rig(detector: &str) -> Rig {
        let (chat, rx) = fake_chat();
        let monitor = Arc::new(Monitor::new(
            "",
            detector,
            &[
                (NAME_BACKGROUND, config::BACKGROUND_THRESHOLD),
                (NAME_DIFFERENCE, config::DIFFERENCE_THRESHOLD),
            ],
            config::ALARM_COOLDOWN,
        ));
        monitor.set_detection_frames(2);
        let stream = Stream::new(config::STREAM_HISTORY);
        let live = Arc::new(Live::new());
        live.set(config::Values {
            alarm_gif_span: Duration::from_millis(300),
            alarm_gif_fps: 10,
            ..live.get()
        });
        let store = Arc::new(Store::new(temp_dir("pipeline"), 1 << 24).unwrap());
        let alarms = Arc::new(Alarms {
            chat: chat as Arc<FakeChat>,
            book: AlarmBook::new(),
            clips: ClipRecorder::new(),
            gifs: Some(store),
            recognizer: None,
        });

        {
            let monitor = monitor.clone();
            stream.add_handler(move |t| monitor.frame(t.wall));
        }
        {
            let (alarms, live) = (alarms.clone(), live.clone());
            stream.add_handler(move |t| {
                alarms.clips.frame(
                    t.frame,
                    t.mono,
                    live.get().hd_gif_width,
                    Duration::ZERO,
                    Duration::ZERO,
                )
            });
        }
        let m = monitor.clone();
        let detectors: Vec<Box<dyn Detector>> = vec![
            Box::new(BackgroundDetector::new()),
            Box::new(FrameDifference::new(move || m.detection_frames())),
        ];
        stream.add_handler(detection_handler(
            monitor.clone(),
            None,
            alarms.clone(),
            live,
            detectors,
            Printing::default(),
        ));
        Rig {
            stream,
            monitor,
            alarms,
            rx,
            jumping: detector == NAME_DIFFERENCE,
        }
    }

    impl Rig {
        /// `still` frames of the empty room, then `moving` with the block going across.
        fn play(&self, still: usize, moving: usize) {
            let mut frames: VecDeque<Frame> = (0..still).map(|_| scene(None)).collect();
            // the frame difference only sees what changes from one frame to the next: for
            // it the block jumps from one side to the other, which is plenty of movement
            let x = |i: usize| {
                if self.jumping {
                    10 + (i % 2) * 100
                } else {
                    10 + i * 2
                }
            };
            frames.extend((0..moving).map(|i| scene(Some(x(i)))));
            let mut camera = Scripted {
                frames,
                delay: Duration::from_millis(10),
            };
            let err = self
                .stream
                .run(&mut camera, &std::sync::atomic::AtomicBool::new(false))
                .unwrap_err();
            assert_eq!(err, "the script is over");
        }

        fn texts(&self) -> Vec<String> {
            let mut out = Vec::new();
            while let Ok(s) = self.rx.recv_timeout(Duration::from_millis(300)) {
                if let Sent::Text(t) = s {
                    out.push(t);
                }
            }
            out
        }
    }

    fn check_alarm_and_gif(detector: &str, still: usize, moving: usize) {
        let r = rig(detector);
        r.play(still, moving);
        let texts = r.texts();
        assert_eq!(
            texts.len(),
            1,
            "one alarm, the cooldown holds back the rest: {texts:?}"
        );
        assert!(
            texts[0].starts_with("Alarm: motion detected at ")
                && texts[0].contains(&format!("({detector} score ")),
            "{}",
            texts[0]
        );
        assert!(
            r.monitor.report().contains("alarms sent: 1"),
            "{}",
            r.monitor.report()
        );

        // the clip was recorded while the camera went on, and is saved under the code in the message
        let code = texts[0]
            .split("/hd ")
            .nth(1)
            .unwrap()
            .trim_end_matches(')')
            .to_owned();
        let store = r.alarms.gifs.as_ref().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while store.get(&code).is_err() {
            assert!(
                Instant::now() < deadline,
                "the GIF was never saved: {}",
                r.alarms.book.report(1)
            );
            thread::sleep(Duration::from_millis(10));
        }
        let data = store.get(&code).unwrap();
        assert!(data.starts_with(b"GIF89a") && data.len() > 100);

        // a reaction to the alarm message gets the GIF as a reply to it
        alarms::on_reaction(
            &r.alarms,
            &crate::telegram::Reaction {
                message_id: 101,
                emoji: "👍".into(),
                from: "bob".into(),
            },
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match r.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Sent::AnimationReply(sent, _, 101)) => {
                    assert_eq!(sent, data);
                    break;
                }
                Ok(_) | Err(_) => assert!(Instant::now() < deadline, "the GIF was never sent"),
            }
        }
    }

    #[test]
    fn a_moving_object_sets_off_the_background_detector() {
        check_alarm_and_gif(NAME_BACKGROUND, 40, 60);
    }

    #[test]
    fn a_moving_object_sets_off_the_difference_detector() {
        check_alarm_and_gif(NAME_DIFFERENCE, 5, 40);
    }

    #[test]
    fn a_still_room_sets_off_nothing() {
        for detector in [NAME_BACKGROUND, NAME_DIFFERENCE] {
            let r = rig(detector);
            r.play(60, 0);
            assert!(r.texts().is_empty(), "{detector}");
            assert!(
                r.monitor.report().contains("alarms sent: 0")
                    && r.monitor.report().contains("frames: 60")
            );
        }
    }

    #[test]
    fn paused_alarms_stay_quiet_and_resume() {
        let r = rig(NAME_DIFFERENCE);
        r.monitor.set_paused(true);
        r.play(5, 20);
        assert!(r.texts().is_empty(), "an alarm while paused");
        r.monitor.set_paused(false);
        r.play(5, 20);
        assert_eq!(r.texts().len(), 1, "no alarm after resuming");
    }

    #[test]
    fn the_detector_can_be_switched_while_running() {
        let mut r = rig(NAME_BACKGROUND);
        r.play(40, 0);
        r.monitor.set_detector(NAME_DIFFERENCE);
        r.jumping = true;
        r.play(5, 20);
        let texts = r.texts();
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].contains("(difference score "), "{}", texts[0]);
    }
}
