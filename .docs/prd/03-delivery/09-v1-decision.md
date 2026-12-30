# 1.0.0 결정

> **Nimwake PRD** › 딜리버리
>
> 출처: [이슈 #134](https://github.com/nimwake/nimwake/issues/134). [§88](01-version-plan.md#88-10-재고-조사)의 재고 조사가 남겨 둔 결정이다

---

## 90. 1.0.0 결정

**올린다. 다만 바로 태그하지 않고, 약속 목록을 담은 `v0.1.x`를 한 주 돌려 본 뒤에
올린다.** 기능은 더하지 않는다. 1.0.0은 기능이 다 있다는 뜻이 아니라, 고정하고
기대도 된다는 뜻이다.

약속 목록은 [CONTRACT.md](../../../CONTRACT.md) 하나다. 이 절은 왜 그렇게 정했는지와
무엇이 남았는지를 적는다.

### 태그하기 전에 남은 것

```text
[x] 결코 동작할 수 없는 설정을 기동 시점에 거부한다   1.0 뒤에 조이면 major다
[x] CONTRACT.md와 그것을 지키는 검사가 든 v0.1.x를 낸다   v0.1.9
[ ] 그 버전이 실기기에서 7일 돈다                  폰 재부팅 한 번을 포함한다
[ ] 그 7일 동안 CONTRACT.md의 약속을 깨는 변경이 필요하지 않았다
[ ] README · SECURITY.md · 이 절의 1.0 이전 문구를 바꾼다
```

7일은 §88이 "한 번 운영해 보면 답이 나온다"고 한 것의 가장 짧은 형태다. 그 사이에
약속을 고쳐야 하면 고치고 다시 센다. 아직 약속이 아니므로 값이 싸다.

### 정한 것

| 물음 (§88 · #134) | 답 |
| --- | --- |
| 공개 API | manifest · app이 받는 것 · HTTP 상태 코드 · 두 바이너리의 플래그와 종료 코드 · 신호 · 상태 JSON · 릴리스 파일의 이름 |
| WebSocket · SSE · 큰 업로드 · 긴 요청 | "약속하지 않음"으로 두고 1.0.0에 간다. 지원을 더하는 것은 minor다. **`501`도 약속하지 않는다** — 약속하면 지원하는 것이 major가 된다 |
| 호환 방향 | 옛 manifest는 새 daemon에서 돈다. 반대는 약속하지 않는다. **daemon을 먼저 올린다** |
| deprecation | 없애기 전에 적어도 minor 하나 동안 `WARN`을 남기며 동작한다. nimwake-android의 계약과 같다 |
| 상태 저장 · 배포 · 롤백 | Core가 하지 않는다. 1.0의 조건이 아니다. nimwake-android가 배포와 롤백을 하고 있고, Core에 저장이 필요했던 사례가 없다 |
| #122 정적 파일 | 1.0.0 뒤의 minor로 미룬다. 아래 |
| 인증 · TLS · 속도 제한 | §61 그대로 범위 밖이다 |

**#122를 미뤄도 되는 이유.** `[static]`은 새 table이고, `[runtime]`이 선택이 되는 것은
넓히는 변경이다. 지금의 manifest는 그대로 돈다. 정적 app에는 깨어남도 pid도 없으므로
상태 JSON의 `state`에 새 값이 생길 수 있다. 그래서 CONTRACT.md가 **읽는 쪽은 모르는
`state`를 받아들여야 한다**고 지금 적는다. 이것이 없으면 #122는 major가 된다.

**순서.** nimwake-android의 계약에는 `nimwake.toml`이 들어 있다. Core가 먼저 1.0.0이
되고, nimwake-android는 그 버전을 고정한 뒤에 1.0.0이 된다.

### 실기기 근거

폰(Galaxy A51 · Android 13 · proot)에서 `v0.1.8`이 돈 기록이다. 2026-12-30 14:58부터
2026-12-31 00:15(KST)까지, 9시간 17분이다.

```text
daemon 재시작      0회
예약된 깨움        매분 도는 app 셋이 각각 557회. 557분에 557번이므로 빠진 것이 없다
예약 요청          557회 모두 200. 스케줄러의 WARN 0건
재적재            20회를 마쳤고 마지막 것이 적용됐다
make verify       nimwake-android의 7단계 통과 (2026-12-30)
```

릴리스 노트가 `v0.1.7`의 수정과 `v0.1.8`을 "실기기 미확인"으로 적은 것은 이것으로
일부 풀린다. **아직 보지 않은 것:** 재부팅한 뒤의 동작, 충전기를 뺀 밤의 예약,
`v0.1.7`의 수정 셋(#124 · #125 · #126)이 각각 고친 조건을 기기에서 따로 재현하는 것.
앞의 둘은 위의 7일에 들어간다. 셋째는 Linux의 E2E가 지키므로 조건으로 두지 않는다.

### 무엇이 약속을 지키나

문서만으로는 지켜지지 않는다. 셋이 나누어 본다.

```text
check-docs.py          CONTRACT.md의 manifest 키 · 기본값 · 플래그가 코드와 같은가.
                       코드에 더하고 적지 않은 것도 걸린다
tests/contract.rs      모든 키를 쓴 manifest로 뜨는가 · 상태 JSON의 필드와 타입 ·
                       모든 플래그 · 종료 코드
아래의 테스트들          나머지. check-docs.py가 이 이름들이 있는지 본다
```

| 약속 | 테스트 |
| --- | --- |
| `400` | `a_request_without_a_host_header_is_rejected` |
| `403` | `a_peer_outside_the_allowlist_is_refused_without_waking_the_app` |
| `404` | `an_unknown_host_wakes_nothing` · `health_probes_do_not_wake_a_sleeping_app` |
| `413` | `a_declared_body_over_the_limit_is_refused_without_waking_the_app` |
| `502` | `an_app_that_never_becomes_ready_returns_502` · `a_proxy_failure_returns_502_and_still_releases_the_lease` |
| `503` | `requests_beyond_the_pending_limit_get_503` · `a_wake_is_refused_when_the_system_is_short_on_memory` |
| `503`과 `Retry-After` | `a_crash_looping_app_stops_being_respawned` |
| `504` | `a_backend_that_never_answers_is_cut_off_with_504` |
| HTTP method | `every_contract_method_passes_through` |
| body를 흘려보낸다 | `a_response_body_is_streamed_not_buffered` · `a_lease_outlives_the_response_body` |
| `X-Forwarded-For` | `the_app_receives_the_forwarded_client_address` · `a_client_supplied_chain_is_preserved_on_the_left` |
| `Nimwake-Scheduled` | `a_scheduled_request_is_not_subject_to_the_allowlist` · `a_forged_schedule_marker_is_stripped` |
| 정지 순서 | `graceful_shutdown_waits_for_the_shutdown_timeout` · `no_child_survives_the_daemon` |
| 재적재 | `a_reload_adds_an_app_without_touching_the_running_ones` · `a_reload_that_fails_validation_changes_nothing` · `status_reports_the_last_reload` |
| 일정의 상태 | `status_reports_the_schedule` |
| `nimwake`의 종료 코드 | `an_unreachable_socket_is_distinct_from_a_config_error` · `a_daemon_error_is_exit_seventy` · `a_missing_socket_path_is_a_config_error` |

약속을 바꿔야 해서 이 테스트를 고친다면, 그것이 major인지 먼저 정한다.

→ [§24 HTTP Contract](../02-architecture/06-gateway-and-requests.md#24-http-contract) ·
[§74 Host Interface](../04-platform/03-host-interface.md#74-host-interface) ·
[§85 Control Socket](../04-platform/03-host-interface.md#85-control-socket) ·
[§88 1.0 재고 조사](01-version-plan.md#88-10-재고-조사)
