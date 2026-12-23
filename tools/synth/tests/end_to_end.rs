use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

const WIDTH: usize = 640;
const HEIGHT: usize = 360;
const SOURCE_FRAME: usize = WIDTH * HEIGHT * 3 / 2;
const OUTPUT_FRAME: usize = WIDTH * HEIGHT * 2;

struct Phone {
    child: Child,
    port: u16,
    _stdout: BufReader<std::process::ChildStdout>,
}

impl Phone {
    fn start(dir: &Path, identity: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_shuttercast-synth"))
            .args(["--bind", "127.0.0.1:0"])
            .args([
                "--width",
                &WIDTH.to_string(),
                "--height",
                &HEIGHT.to_string(),
            ])
            .args([
                "--fps",
                "30",
                "--bitrate",
                "2000",
                "--frames",
                "60",
                "--seconds",
                "30",
            ])
            .arg("--identity")
            .arg(dir.join(identity))
            .arg("--dump-yuv")
            .arg(dir.join("source.yuv"))
            .stdout(Stdio::piped())
            .spawn()
            .expect("the synthetic phone can be started");
        let mut stdout = BufReader::new(child.stdout.take().expect("the phone logs to stdout"));
        let mut port = None;
        let mut line = String::new();
        while port.is_none() && stdout.read_line(&mut line).is_ok_and(|read| read > 0) {
            port = line.split_whitespace().find_map(|token| {
                let (_, port) = token.rsplit_once(':')?;
                port.parse::<u16>().ok()
            });
            line.clear();
        }
        match port {
            Some(port) => Self {
                child,
                port,
                _stdout: stdout,
            },
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the synthetic phone did not report the port it listens on");
            }
        }
    }
}

impl Drop for Phone {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn desktop_binary() -> Option<PathBuf> {
    let path = Path::new(env!("CARGO_BIN_EXE_shuttercast-synth"))
        .parent()?
        .join("shuttercast");
    if path.exists() {
        Some(path)
    } else {
        eprintln!(
            "skipped: build the workspace first so that {} exists",
            path.display()
        );
        None
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("shuttercast-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_desktop(desktop: &Path, dir: &Path, port: u16, accept_new: bool, output: &str) -> bool {
    let mut command = Command::new(desktop);
    command
        .args(["--headless", "--connect", &format!("127.0.0.1:{port}")])
        .args(["--vcam", "none", "--sink-file"])
        .arg(dir.join(output))
        .args([
            "--width",
            &WIDTH.to_string(),
            "--height",
            &HEIGHT.to_string(),
        ])
        .args(["--fps", "30", "--duration", "3"])
        .env("XDG_CONFIG_HOME", dir.join("config"));
    if accept_new {
        command.arg("--accept-new");
    }
    command
        .status()
        .expect("the desktop app can be started")
        .success()
}

fn counter(frame: &[u8]) -> usize {
    let mut value = 0;
    for bit in 0..8 {
        let x = 12 + bit * 24;
        if frame[(12 * WIDTH + x) * 2] > 128 {
            value |= 1 << bit;
        }
    }
    value
}

fn luma_psnr(frame: &[u8], reference: &[u8]) -> f64 {
    let mut error = 0.0;
    for index in 0..WIDTH * HEIGHT {
        let difference = f64::from(frame[index * 2]) - f64::from(reference[index]);
        error += difference * difference;
    }
    let mse = error / (WIDTH * HEIGHT) as f64;
    if mse == 0.0 {
        99.0
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    }
}

fn check_stream(dir: &Path, output: &str) -> usize {
    let source = std::fs::read(dir.join("source.yuv")).unwrap();
    let received = std::fs::read(dir.join(output)).unwrap();
    assert_eq!(
        source.len() % SOURCE_FRAME,
        0,
        "the source dump is truncated"
    );
    assert_eq!(
        received.len() % OUTPUT_FRAME,
        0,
        "the output file is truncated"
    );
    let frames = received.len() / OUTPUT_FRAME;
    assert!(frames >= 55, "only {frames} frames arrived");
    let mut previous = None;
    let mut worst = f64::MAX;
    for index in 0..frames {
        let frame = &received[index * OUTPUT_FRAME..(index + 1) * OUTPUT_FRAME];
        let number = counter(frame);
        if let Some(previous) = previous {
            assert!(number > previous, "frame {index} arrived out of order");
        }
        previous = Some(number);
        let reference = &source[number * SOURCE_FRAME..number * SOURCE_FRAME + WIDTH * HEIGHT];
        worst = worst.min(luma_psnr(frame, reference));
    }
    assert!(worst > 30.0, "the worst frame has a PSNR of {worst:.1} dB");
    frames
}

#[test]
fn the_pipeline_delivers_every_frame_and_remembers_the_phone() {
    let Some(desktop) = desktop_binary() else {
        return;
    };
    let dir = temp_dir("pipeline");
    let phone = Phone::start(&dir, "phone.pem");
    assert!(run_desktop(&desktop, &dir, phone.port, true, "first.yuyv"));
    let frames = check_stream(&dir, "first.yuyv");
    assert!(run_desktop(
        &desktop,
        &dir,
        phone.port,
        false,
        "second.yuyv"
    ));
    let again = check_stream(&dir, "second.yuyv");
    assert!(frames >= 55 && again >= 55);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_phone_with_another_certificate_is_refused() {
    let Some(desktop) = desktop_binary() else {
        return;
    };
    let dir = temp_dir("impostor");
    let first = Phone::start(&dir, "phone.pem");
    assert!(run_desktop(&desktop, &dir, first.port, true, "first.yuyv"));
    drop(first);
    let impostor = Phone::start(&dir, "impostor.pem");
    assert!(
        !run_desktop(&desktop, &dir, impostor.port, false, "second.yuyv"),
        "a changed certificate must not be trusted"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
