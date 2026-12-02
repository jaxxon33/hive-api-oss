//! Live desktop check against a real daemon, through the real service and SSH
//! transport. Usage:
//! desktop-live-check <host> <key> <known_hosts> [steps] [out-prefix]
//! where steps is a comma list of state, frame, stop, resume, wait
//! (default `state,frame`). Each frame is written to `<out-prefix>-<n>.jpg`.
use std::{sync::Arc, time::Duration, time::Instant};

use hive_api::desktop::{DesktopService, DesktopSettings, FrameOutcome, SshTransport, Tuning};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    anyhow::ensure!(args.len() >= 4, "usage: desktop-live-check <host> <key> <known_hosts> [steps] [out-prefix]");
    let settings = DesktopSettings::new(&args[1], "hive-desktop", args[2].clone().into(), args[3].clone().into())?;
    let desk = DesktopService::new(
        Arc::new(SshTransport::new(settings.clone())?),
        Arc::new(SshTransport::new(settings)?),
        Tuning::default(),
    );
    let steps = args.get(4).map_or("state,frame", String::as_str);
    let prefix = args.get(5).map_or("/tmp/desktop-live", String::as_str);
    let mut frames = 0;
    for step in steps.split(',') {
        let started = Instant::now();
        let result = match step {
            "state" => format!("{:?}", desk.state().await),
            "frame" => match desk.frame().await {
                Ok(FrameOutcome::Frame(f)) => {
                    frames += 1;
                    let path = format!("{prefix}-{frames}.jpg");
                    std::fs::write(&path, &f.jpeg)?;
                    format!(
                        "{}x{} {} bytes, state {:?}, age {} ms, epoch {} gen {}, display {:?} -> {path}",
                        f.width,
                        f.height,
                        f.jpeg.len(),
                        f.state,
                        f.age_ms,
                        f.epoch,
                        f.gen,
                        f.display
                    )
                }
                other => format!("{other:?}"),
            },
            "stop" => format!("{:?}", desk.stop().await),
            "resume" => {
                let seen = desk.state().await.map_err(|e| anyhow::anyhow!("{e:?}"))?;
                let started = Instant::now();
                let outcome = desk.resume(seen.epoch.clone(), seen.gen).await;
                format!(
                    "from {:?} {}/{}: {outcome:?} ({} ms)",
                    seen.state,
                    seen.epoch,
                    seen.gen,
                    started.elapsed().as_millis()
                )
            }
            "wait" => {
                tokio::time::sleep(Duration::from_millis(1100)).await;
                "1.1 s".into()
            }
            other => anyhow::bail!("unknown step {other}"),
        };
        println!("{step} ({} ms): {result}", started.elapsed().as_millis());
    }
    Ok(())
}
