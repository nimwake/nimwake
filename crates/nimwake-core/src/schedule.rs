//! 정해진 시각에 application을 깨운다. (PRD §89)
//!
//! **Core는 깨우기만 한다.** 작업은 application이 한다.
//!
//! 타이머는 daemon에 하나다. app마다 걸지 않는다 — 전부 잠든 60초 동안 자발적
//! 깨어남이 **0회**로 측정되어 있고(§51), app마다 타이머를 걸면 그것이 무너진다.
//! 일정이 하나도 없으면 타이머 없이 재적재만 기다린다.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::task::{AbortHandle, JoinSet};
use tracing::{info, warn};

use crate::app::{AppHandle, AppSpec};
use crate::gateway::scheduled_request;
use crate::AppRegistry;

/// 한 번에 자는 최대 시간. (PRD §89)
///
/// **벽시계가 움직인 것을 알아채기 위한 상한이다.** 잠은 단조 시계를 쓰므로 그
/// 사이에 시각이 맞춰지거나 기기가 잠들었다 깨면 due를 지나칠 수 있다. cron의
/// 최소 단위가 1분이므로 그보다 자주 볼 이유가 없다. 재적재는 이것을 기다리지
/// 않는다 — [`AppRegistry::reloaded`]가 바로 깨운다.
///
/// 비용을 쟀다 — 일정 하나로 120초 동안 **자발적 깨어남 4회**, 시간당 120회다.
/// 슬라이스마다 두 번인 셈이다(깨고 다시 잠든다). CPU는 0.000%로 측정 단위
/// 아래다. 일정이 없으면 이 비용도 0이다.
const SLICE: Duration = Duration::from_secs(60);

/// 예정된 깨움 하나의 기록. **가장 최근 예정 시각의 것만** 메모리에 둔다. (PRD §85, §89)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastWake {
    /// 예정 시각.
    pub due: SystemTime,
    /// 깨우기 시작한 시각. `due`와의 차이가 늦은 정도다. 건너뛰었으면 `None`.
    pub started: Option<SystemTime>,
    /// 결과. 아직 진행 중이면 `None`.
    pub result: Option<WakeResult>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeResult {
    /// 깨웠다. `path`를 적었으면 app이 돌려준 상태 코드가 있고, 4xx · 5xx가 아니다.
    Ok(Option<u16>),
    /// app을 띄우지 못했다. backoff(§77)와 메모리 부족(§78)도 여기다.
    StartFailed,
    /// 요청이 4xx · 5xx를 받았거나, 응답을 받지 못했다(`None`).
    RequestFailed(Option<u16>),
    /// 이전 깨움이 끝나지 않아 건너뛰었다.
    Skipped,
}

/// 다음 due를 찾는다. 일정이 하나도 없으면 `None`.
///
/// `(시각, app 이름)`을 돌려준다. 같은 시각에 여럿이면 이름 순으로 하나씩 본다.
#[must_use]
fn next_due(registry: &AppRegistry, after: SystemTime) -> Option<(SystemTime, Vec<String>)> {
    let mut earliest: Option<SystemTime> = None;
    let mut names: Vec<String> = Vec::new();

    for handle in registry.apps() {
        let spec = handle.spec();
        let Some(schedule) = &spec.schedule else {
            continue;
        };
        let Some(due) = schedule.wake.next_after(after) else {
            continue;
        };

        match earliest {
            Some(current) if due > current => {}
            Some(current) if due == current => names.push(spec.name.clone()),
            _ => {
                earliest = Some(due);
                names = vec![spec.name.clone()];
            }
        }
    }

    earliest.map(|due| {
        names.sort();
        (due, names)
    })
}

/// daemon과 같은 수명으로 돈다. 일정이 없으면 재적재만 기다린다. (PRD §89)
pub async fn run(registry: Arc<AppRegistry>) {
    let mut wakes = Wakes::default();

    loop {
        let now = SystemTime::now();
        let Some((due, names)) = next_due(&registry, now) else {
            // **일정이 없으면 타이머를 걸지 않는다.** 일정이 생기는 길은
            // 재적재뿐이므로 그것만 기다린다.
            registry.reloaded().await;
            continue;
        };

        let wait = due.duration_since(now).unwrap_or(Duration::ZERO);
        tokio::select! {
            () = tokio::time::sleep(wait.min(SLICE)) => {}
            // 더 이른 일정이 생겼을 수 있다. 아래에서 다시 계산한다.
            () = registry.reloaded() => {}
        }

        // **잠에서 깬 뒤 벽시계로 다시 확인한다.**
        //
        // `tokio::time::sleep`은 단조 시계를 쓰고 due는 벽시계다. 둘이 어긋나면
        // 잠이 due보다 **일찍** 끝날 수 있다 — 실제로 3초 일찍 깨는 것을 봤다.
        //
        // 그대로 깨우면 다음 루프가 같은 due를 다시 보고 **두 번 깨운다.** due를
        // 지났는지 벽시계로 확인하고, 아니면 다시 계산한다.
        if SystemTime::now() < due {
            continue;
        }

        for name in names {
            // 없으면 재적재로 사라진 것이다. 이상한 일이 아니다.
            if let Some(handle) = registry.get(&name) {
                wakes.start(handle, due);
            }
        }
    }
}

/// 진행 중인 깨움들. **app마다 많아야 하나다.** (PRD §89)
///
/// 스케줄러 루프는 여기서 기다리지 않는다. 기다리면 한 app의 `keep_awake_seconds`
/// 나 느린 응답이 다른 app의 일정을 밀어내고, 그 사이의 due는 사라진다 (#125).
///
/// drop되면 전부 취소된다. daemon이 종료할 때 스케줄러와 함께 끝난다.
#[derive(Default)]
struct Wakes {
    tasks: JoinSet<()>,
    running: HashMap<String, (Arc<AppSpec>, AbortHandle)>,
}

impl Wakes {
    /// 깨움을 띄운다. 같은 app의 이전 깨움이 끝나지 않았으면 **건너뛴다.**
    ///
    /// 겹쳐 띄우면 due보다 오래 걸리는 작업이 끝없이 쌓인다 (Invariant 9). 미뤘다가
    /// 돌리는 것은 따라잡기이고, 그것은 하지 않기로 했다. 띄웠으면 `true`.
    fn start(&mut self, handle: AppHandle, due: SystemTime) -> bool {
        while self.tasks.try_join_next().is_some() {}
        self.running.retain(|_, (_, task)| !task.is_finished());

        if let Some((spec, task)) = self.running.get(handle.name()) {
            if Arc::ptr_eq(spec, handle.spec()) {
                warn!(
                    app = handle.name(),
                    "skipping a scheduled wake; the previous one has not finished",
                );
                handle.update_last_wake(|last| {
                    *last = Some(LastWake {
                        due,
                        started: None,
                        result: Some(WakeResult::Skipped),
                    });
                });
                return false;
            }
            // 재적재가 app을 교체했다. 이전 깨움이 쥔 것은 이미 정지된 process의
            // lease다. 새 app의 일정을 막을 이유가 없다.
            task.abort();
        }

        let name = handle.name().to_owned();
        let spec = Arc::clone(handle.spec());
        handle.update_last_wake(|last| {
            *last = Some(LastWake {
                due,
                started: Some(SystemTime::now()),
                result: None,
            });
        });
        let task = self.tasks.spawn(wake(handle, due));
        self.running.insert(name, (spec, task));
        true
    }
}

/// app 하나를 깨운다. 실패하면 로그만 남긴다. (PRD §89)
///
/// **재시도하지 않는다.** 재시도는 따라잡기의 다른 이름이고, 따라잡기를 하지
/// 않는 이유(상태 저장이 없다 · 몰아친다)가 그대로 적용된다.
async fn wake(handle: AppHandle, due: SystemTime) {
    // 그 사이 다음 due를 건너뛰었으면 그것이 더 최근이다. 덮지 않는다.
    let record = |result| {
        handle.update_last_wake(|last| {
            if let Some(last) = last.as_mut().filter(|last| last.due == due) {
                last.result = Some(result);
            }
        });
    };
    let name = handle.name();
    let spec = handle.spec();
    let Some(schedule) = &spec.schedule else {
        return;
    };

    let lease = match handle.acquire().await {
        Ok(lease) => lease,
        Err(error) => {
            // §77 backoff 중이거나 §78로 거절됐거나 기동이 실패했다. 어느
            // 쪽이든 다음 due를 기다린다.
            warn!(app = %name, %error, "scheduled wake did not start the application");
            record(WakeResult::StartFailed);
            return;
        }
    };

    info!(
        app = %name,
        keep_awake_seconds = schedule.keep_awake_seconds,
        path = schedule.path.as_deref().unwrap_or("-"),
        "scheduled wake",
    );

    // 경로를 적었으면 한 번 찝는다.
    //
    // **웹 서버 모양의 app을 그냥 깨우면 아무 일도 일어나지 않는다.** 서버가
    // 뜨기만 한다.
    if let Some(path) = &schedule.path {
        let header_timeout = spec.lifecycle.response_header_timeout();
        match scheduled_request(&lease, &spec.server.host, path, header_timeout).await {
            // 작업이 돌지 않았을 수 있다. 응답을 볼 사람이 없으므로 로그가 유일한
            // 단서다.
            Ok(status) if status.is_client_error() || status.is_server_error() => {
                warn!(
                    app = %name,
                    status = status.as_u16(),
                    %path,
                    "scheduled request was answered with an error",
                );
                record(WakeResult::RequestFailed(Some(status.as_u16())));
            }
            Ok(status) => {
                info!(app = %name, status = status.as_u16(), %path, "scheduled request");
                record(WakeResult::Ok(Some(status.as_u16())));
            }
            Err(error) => {
                warn!(app = %name, %error, %path, "scheduled request failed");
                record(WakeResult::RequestFailed(None));
            }
        }
    } else {
        record(WakeResult::Ok(None));
    }

    // keep_awake 동안 lease를 쥔다. 그동안 idle timeout도 §80 eviction도
    // 이 app을 건드리지 않는다.
    if schedule.keep_awake_seconds > 0 {
        tokio::time::sleep(Duration::from_secs(schedule.keep_awake_seconds)).await;
    }
    drop(lease);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{FakeRuntime, FakeRuntimeConfig};
    use crate::Limits;

    const DUE: SystemTime = SystemTime::UNIX_EPOCH;

    fn spec(name: &str, port: u16, keep_awake: Option<u64>) -> AppSpec {
        let schedule = keep_awake.map_or(String::new(), |seconds| {
            format!("[schedule]\nwake = \"* * * * *\"\nkeep_awake_seconds = {seconds}\n")
        });
        AppSpec::from_toml(&format!(
            "name = \"{name}\"\n\
             [server]\nhost = \"{name}.localhost\"\nport = {port}\n\
             [runtime]\ncommand = [\"true\"]\nworking_dir = \".\"\n\
             {schedule}"
        ))
        .expect("test spec parses")
    }

    fn registry(specs: Vec<AppSpec>) -> AppRegistry {
        AppRegistry::build(
            specs,
            8080,
            Arc::new(FakeRuntime::default()),
            Limits::default(),
        )
        .expect("valid specs")
    }

    /// 일정이 하나도 없으면 `None`. **그때는 타이머를 걸지 않는다.** (PRD §89)
    #[tokio::test]
    async fn no_schedule_means_no_due() {
        let registry = registry(vec![spec("plain", 3101, None)]);
        assert!(next_due(&registry, SystemTime::now()).is_none());
    }

    /// 기다리기 전에 끝난 재적재도 잃지 않는다. (#124)
    #[tokio::test]
    async fn a_reload_before_the_wait_is_not_lost() {
        let registry = registry(vec![spec("plain", 3101, None)]);
        registry
            .reload(vec![spec("timed", 3102, Some(0))])
            .await
            .expect("reload is valid");
        tokio::time::timeout(Duration::from_secs(5), registry.reloaded())
            .await
            .expect("the reload left a permit");
    }

    /// 같은 app은 겹치지 않고, 다른 app은 막지 않으며, 끝나면 다시 띄운다. (#125)
    #[tokio::test(start_paused = true)]
    async fn an_overlapping_wake_is_skipped_only_for_the_same_app() {
        let registry = registry(vec![
            spec("held", 3101, Some(600)),
            spec("other", 3102, Some(0)),
        ]);
        let held = registry.get("held").expect("registered");
        let other = registry.get("other").expect("registered");
        let mut wakes = Wakes::default();

        assert!(wakes.start(held.clone(), DUE));
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(!wakes.start(held.clone(), DUE), "아직 깨어 있으면 건너뛴다");
        assert!(wakes.start(other, DUE), "다른 app은 막지 않는다");

        tokio::time::sleep(Duration::from_secs(600)).await;
        assert!(wakes.start(held, DUE), "끝났으면 다시 띄운다");
    }

    /// 재적재로 교체된 app은 이전 깨움에 막히지 않는다. (#125)
    #[tokio::test(start_paused = true)]
    async fn a_replaced_app_is_not_blocked_by_its_previous_wake() {
        let registry = registry(vec![spec("held", 3101, Some(600))]);
        let mut wakes = Wakes::default();
        assert!(wakes.start(registry.get("held").expect("registered"), DUE));
        tokio::time::sleep(Duration::from_secs(60)).await;

        registry
            .reload(vec![spec("held", 3101, Some(601))])
            .await
            .expect("reload is valid");
        assert!(wakes.start(registry.get("held").expect("registered"), DUE));
    }

    /// 진행 중 · 성공 · 건너뜀이 기록에서 갈린다. (PRD §85)
    #[tokio::test(start_paused = true)]
    async fn the_last_wake_is_recorded() {
        let registry = registry(vec![spec("held", 3101, Some(600))]);
        let held = registry.get("held").expect("registered");
        let mut wakes = Wakes::default();
        assert_eq!(held.last_wake(), None);

        wakes.start(held.clone(), DUE);
        let last = held.last_wake().expect("recorded");
        assert_eq!((last.due, last.result), (DUE, None), "아직 진행 중이다");
        assert!(last.started.is_some());

        // 결과는 `keep_awake_seconds`가 끝나기를 기다리지 않는다.
        tokio::time::sleep(Duration::from_secs(60)).await;
        let last = held.last_wake().expect("recorded");
        assert_eq!(last.result, Some(WakeResult::Ok(None)));

        let next = DUE + Duration::from_secs(60);
        wakes.start(held.clone(), next);
        let skipped = LastWake {
            due: next,
            started: None,
            result: Some(WakeResult::Skipped),
        };
        assert_eq!(held.last_wake(), Some(skipped));
        // 앞의 깨움이 끝나도 더 최근 것을 덮지 않는다.
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(held.last_wake(), Some(skipped));
    }

    /// 재적재가 건드리지 않은 app은 기록을 이어 가고, 교체된 app은 새로 시작한다.
    #[tokio::test(start_paused = true)]
    async fn a_reload_keeps_the_record_of_an_unchanged_app_only() {
        let registry = registry(vec![
            spec("same", 3101, Some(0)),
            spec("edited", 3102, Some(0)),
        ]);
        let mut wakes = Wakes::default();
        for handle in registry.apps() {
            wakes.start(handle, DUE);
        }
        registry
            .reload(vec![
                spec("same", 3101, Some(0)),
                spec("edited", 3102, Some(1)),
            ])
            .await
            .expect("reload is valid");
        assert!(registry
            .get("same")
            .expect("registered")
            .last_wake()
            .is_some());
        assert_eq!(
            registry.get("edited").expect("registered").last_wake(),
            None
        );
    }

    /// 띄우지 못한 것이 성공으로 보이지 않는다.
    #[tokio::test(start_paused = true)]
    async fn a_failed_start_is_recorded() {
        let runtime = FakeRuntime::new(FakeRuntimeConfig {
            failing_starts: 1,
            ..FakeRuntimeConfig::default()
        });
        let registry = AppRegistry::build(
            vec![spec("broken", 3101, Some(0))],
            8080,
            Arc::new(runtime),
            Limits::default(),
        )
        .expect("valid specs");
        let broken = registry.get("broken").expect("registered");
        let mut wakes = Wakes::default();
        wakes.start(broken.clone(), DUE);
        tokio::time::sleep(Duration::from_secs(5)).await;
        let last = broken.last_wake().expect("recorded");
        assert_eq!(last.result, Some(WakeResult::StartFailed));
    }
}
