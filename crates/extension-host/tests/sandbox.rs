//! Production `AppContainer` coverage for capability-free extension execution and lifecycle.
#![cfg(windows)]
#[path = "support/debugger.rs"]
mod debugger;
mod support;
#[path = "support/worker_tests.rs"]
mod worker_tests;
use std::{collections::BTreeMap, sync::Arc};
use transmog_extension_supervisor::{HostConfig, Runner};
use transmog_extensions::*;
use worker_tests::WorkerTest;

#[tokio::test]
async fn minimal_starter_executes_without_header_or_body_access() {
    let case = WorkerTest::acquire(1).await;
    let mut manifest = Manifest::parse(
        include_bytes!("../../../extensions/starter/manifest.json"),
        true,
    )
    .unwrap();
    manifest.id = case.package().into();
    let snapshot = Snapshot::new(
        manifest,
        BTreeMap::from([(
            "main.js".into(),
            Arc::<[u8]>::from(include_bytes!("../../../extensions/starter/main.js").as_slice()),
        )]),
    )
    .unwrap();
    let runner = Runner::start(
        &HostConfig {
            executable: support::host_executable().into(),
        },
        snapshot,
        "response-overview",
    )
    .unwrap();
    for (status, expected) in [
        (Some(200), ParseStatus::Complete),
        (None, ParseStatus::Unavailable),
    ] {
        let mut fixture = input();
        fixture.response.as_mut().unwrap().status = status;
        let step = runner
            .invoke(Invocation::Visualize {
                input: Box::new(fixture),
            })
            .await
            .unwrap();
        let VisualizationStep::Document { document } = step else {
            panic!("document required")
        };
        assert_eq!(document.title, "Response overview");
        assert_eq!(document.status, expected);
        assert_eq!(
            document.roots[0].value,
            Some(Value::String(status.map_or_else(
                || "No retained response status".into(),
                |status| status.to_string()
            )))
        );
    }
    runner.stop();
}

#[tokio::test]
async fn debugger_logpoints_complete_visualizers_through_the_authenticated_host_pipe() {
    use transmog_extensions::debugger::{DebugAction, DebugEventKind, SourceBreakpoint};
    let test = WorkerTest::acquire(1).await;
    let snapshot = test.snapshot("export function visualize(){\n const local=7;\n return {kind:'document',document:{title:'Logpoint',status:'complete',presentation:'tree',roots:[]}};\n}");
    let session = debugger::session('1');
    let owner = Arc::clone(&session);
    let runner = tokio::task::spawn_blocking(move || {
        Runner::start_debug(
            &HostConfig {
                executable: support::host_executable().into(),
            },
            snapshot,
            "view",
            &owner,
        )
    })
    .await
    .unwrap()
    .unwrap();
    session
        .command(DebugAction::Breakpoints {
            values: vec![SourceBreakpoint {
                id: 77,
                condition: None,
                log_expression: Some("'value ' + local".into()),
                location: SourceLocation {
                    source: "file:///transmog-extension/src/main.js".into(),
                    line: 3,
                    column: 1,
                },
            }],
        })
        .unwrap();
    debugger::wait(&session, |event| matches!(event, DebugEventKind::Sources { breakpoints, .. } if breakpoints.iter().any(|point| point.id == 77 && point.resolved.is_some()))).await;
    runner
        .invoke(Invocation::Visualize {
            input: Box::new(input()),
        })
        .await
        .unwrap();
    debugger::wait(&session, |event| matches!(event, DebugEventKind::Logpoint { text, thrown: false, .. } if text == "value 7")).await;
    assert!(session.page(0).paused.is_none());
    assert!(!runner.is_stopped());
    session.stop("Test ended");
}

#[tokio::test]
async fn closing_the_workspace_during_initialization_preserves_the_visualizer_worker() {
    let test = WorkerTest::acquire(1).await;
    let snapshot = test.snapshot(
        "debugger; export function visualize() {
            return {kind:'document',document:{title:'Ready',status:'complete',presentation:'tree',roots:[]}}
        }",
    );
    let session = debugger::workspace_session('2');
    let owner = Arc::clone(&session);
    let startup = tokio::task::spawn_blocking(move || {
        Runner::start_debug(
            &HostConfig {
                executable: support::host_executable().into(),
            },
            snapshot,
            "view",
            &owner,
        )
    });
    debugger::pause(&session, 0).await;
    session.request_detach().unwrap();
    let runner = startup.await.unwrap().unwrap();
    assert!(session.detached());
    runner
        .invoke(Invocation::Visualize {
            input: Box::new(input()),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn debugger_preserves_initializer_heap_locals_and_idle_detach_in_the_real_sandbox() {
    use transmog_extensions::debugger::{DebugAction, DebugEventKind};
    // This case deliberately outlasts the callback budget while paused and then
    // exercises the production subsecond inspection deadlines. Keep unrelated
    // worker allocation and timeout stress out of that timing measurement.
    let test = WorkerTest::acquire(worker_tests::PARALLEL_TESTS).await;
    let snapshot=test.snapshot("globalThis.starts=1;debugger; export function visualize(input){const local=7;debugger;console.log('starts',globalThis.starts++);return {kind:'document',document:{title:'Debug',status:'complete',presentation:'tree',roots:[]}}} ");
    let session = debugger::session('a');
    let owner = Arc::clone(&session);
    let startup = tokio::task::spawn_blocking(move || {
        Runner::start_debug(
            &HostConfig {
                executable: support::host_executable().into(),
            },
            snapshot,
            "view",
            &owner,
        )
    });
    let init = debugger::pause(&session, 0).await;
    debugger::resume(&session, init);
    let runner = startup.await.unwrap().unwrap();
    let worker = Arc::clone(&runner);
    let call = tokio::spawn(async move {
        worker
            .invoke(Invocation::Visualize {
                input: Box::new(input()),
            })
            .await
    });
    let pause = debugger::pause(&session, init).await;
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    debugger::local_seven(&session, pause).await;
    debugger::resume(&session, pause);
    call.await.unwrap().unwrap();
    session.command(DebugAction::Detach).unwrap();
    debugger::wait(&session, |event| matches!(event, DebugEventKind::Detached)).await;
    runner
        .invoke(Invocation::Visualize {
            input: Box::new(input()),
        })
        .await
        .unwrap();
    assert!(
        runner
            .logs()
            .iter()
            .flat_map(|run| &run.records)
            .any(|record| record.text == "starts 2")
    );
    let session = debugger::session('b');
    runner.attach_debugger(Arc::clone(&session)).unwrap();
    let worker = Arc::clone(&runner);
    let call = tokio::spawn(async move {
        worker
            .invoke(Invocation::Visualize {
                input: Box::new(input()),
            })
            .await
    });
    let pause = debugger::pause(&session, 0).await;
    debugger::local_seven(&session, pause).await;
    debugger::resume(&session, pause);
    call.await.unwrap().unwrap();
    assert!(
        runner
            .logs()
            .iter()
            .flat_map(|run| &run.records)
            .any(|record| record.text == "starts 3")
    );
    session.stop("Test ended");
    assert!(runner.is_stopped());
}

impl WorkerTest {
    fn snapshot(&self, source: &str) -> Snapshot {
        let helper = "class Target { static title; static { this.title = 'Structured view'; } } export const title = Target.title;";
        let manifest:Manifest=serde_json::from_value(serde_json::json!({
        "formatVersion":1,"apiVersion":1,"runtime":"javascript-es2022","id":self.package(),"version":"1.0.0","name":"Example worker",
        "visualizers":[{"id":"view","name":"View","entry":"src/main.js","surfaces":["body"],
            "inputs":{"request":{"headers":["x-kind"],"body":"none"},"response":{"headers":["content-type"],"body":"optional"}},
            "matches":[{"direction":"response","contentTypes":["application/example"]}],
            "limits":{"inputBytes":1_048_576,"outputBytes":1_048_576,"heapBytes":67_108_864,"durationMs":1000,"nodes":1000}}],
        "files":[{"path":"src/main.js","bytes":source.len()},{"path":"src/helper.mjs","bytes":helper.len()}]
    })).unwrap();
        Snapshot::new(
            manifest,
            BTreeMap::from([
                ("src/main.js".into(), Arc::<[u8]>::from(source.as_bytes())),
                (
                    "src/helper.mjs".into(),
                    Arc::<[u8]>::from(helper.as_bytes()),
                ),
            ]),
        )
        .unwrap()
    }

    fn snapshot_with_modules(&self, source: &str, modules: &[(&str, &str)]) -> Snapshot {
        let mut candidate = self.snapshot(source);
        for &(path, source) in modules {
            candidate.manifest.files.push(Payload {
                path: path.into(),
                bytes: Some(source.len() as u64),
                sha256: None,
            });
            candidate
                .files
                .insert(path.into(), Arc::<[u8]>::from(source.as_bytes()));
        }
        Snapshot::new(candidate.manifest, candidate.files).unwrap()
    }

    fn snapshot_with_limits(&self, source: &str, heap_bytes: usize, duration_ms: u64) -> Snapshot {
        let mut candidate = self.snapshot(source);
        candidate.manifest.visualizers[0].limits.heap_bytes = heap_bytes;
        candidate.manifest.visualizers[0].limits.duration_ms = duration_ms;
        Snapshot::new(candidate.manifest, candidate.files).unwrap()
    }
}
fn start(snapshot: Snapshot) -> Result<Arc<Runner>, Failure> {
    Runner::start(
        &HostConfig {
            executable: support::host_executable().into(),
        },
        snapshot,
        "view",
    )
}
fn input() -> VisualizationInput {
    VisualizationInput {
        instance_id: "instance-one".into(),
        exchange_id: "exchange-one".into(),
        request_number: "1".into(),
        generation: "1".into(),
        direction: Direction::Response,
        request: Some(MessageInput {
            evidence_id: "request-one".into(),
            headers: vec![Header {
                source_id: None,
                index: 0,
                name: "Cookie".into(),
                value: Some(b"must-not-cross".to_vec()),
                redacted: false,
                original_bytes: Some("14".into()),
            }],
            body: Some(BodyReference {
                source_id: "forbidden-request".into(),
                length: "4".into(),
                availability: "complete".into(),
            }),
            method: Some("POST".into()),
            path: Some("/example".into()),
            status: None,
        }),
        response: Some(MessageInput {
            evidence_id: "response-one".into(),
            headers: vec![],
            body: Some(BodyReference {
                source_id: "response-body".into(),
                length: "4".into(),
                availability: "complete".into(),
            }),
            method: None,
            path: None,
            status: Some(200),
        }),
    }
}
const DOCUMENT: &str =
    "{kind:'document',document:{title:'View',status:'complete',presentation:'tree',roots:[]}}";

#[tokio::test]
async fn live_batches_use_frozen_projected_inputs_and_bounded_source_continuations() {
    let case = WorkerTest::acquire(1).await;
    let source = r"
function render() {return {kind:'document',document:{title:'Snapshot',status:'complete',presentation:'tree',roots:[]}};}
function traffic(events,info) {
  if (!Object.isFrozen(events) || !Object.isFrozen(events[0].input) || !Object.isFrozen(info) || info.missedHints !== '3') throw new Error('unbounded live input');
  const event=events[0];
  if(event.exchangeId !== event.input.exchangeId || event.phase !== 'bodyCompleted' || event.input.request.headers.length || event.input.request.body) throw new Error('invalid live projection');
  return {kind:'needInput',token:'live-bytes',reads:[{sourceId:event.input.response.body.sourceId,offset:'0',maxBytes:4}]};
}
function finish(token,pages) {return {kind:'document',document:{title:'Live bytes',status:'complete',presentation:'tree',roots:[{id:'live',name:'Live value',value:{kind:'integer',value:String(pages[0].bytes[0])},spans:[{sourceId:pages[0].sourceId,offset:'0',length:'4'}]}]}};}
// Private names must not shadow the public aliases used for dispatch.
function visualize() {throw new Error('private visualize');}
function onTraffic() {throw new Error('private onTraffic');}
function resume() {throw new Error('private resume');}
export {render as visualize, traffic as onTraffic, finish as resume};
";
    let original = case.snapshot(source);
    let mut manifest = original.manifest.clone();
    manifest.visualizers[0].live_updates = Some(LiveUpdates {
        events: vec![Direction::Response],
        body_progress: false,
    });
    let runner = start(Snapshot::new(manifest, original.files).unwrap()).unwrap();
    runner
        .invoke(Invocation::Visualize {
            input: Box::new(input()),
        })
        .await
        .unwrap();
    let mut update = input();
    update.exchange_id = "exchange-two".into();
    update.request_number = "2".into();
    update.generation = "2".into();
    update
        .response
        .as_mut()
        .unwrap()
        .body
        .as_mut()
        .unwrap()
        .source_id = "live-body".into();
    let event = TrafficEvent {
        sequence: "1".into(),
        exchange_id: "exchange-two".into(),
        direction: Direction::Response,
        phase: TrafficPhase::BodyCompleted,
        revision: "2".into(),
        input: update,
    };
    assert!(matches!(
        runner
            .invoke(Invocation::Traffic {
                events: vec![event],
                missed_hints: "3".into()
            })
            .await
            .unwrap(),
        VisualizationStep::NeedInput { .. }
    ));
    let output = runner
        .invoke(Invocation::Resume {
            token: "live-bytes".into(),
            pages: vec![BytePage {
                source_id: "live-body".into(),
                offset: "0".into(),
                bytes: vec![7, 8, 9, 10],
            }],
        })
        .await
        .unwrap();
    let VisualizationStep::Document { document } = output else {
        panic!("document expected")
    };
    assert_eq!(document.roots[0].value, Some(Value::Integer("7".into())));
    runner.stop();
}

#[tokio::test]
async fn declared_context_continuations_receive_only_projected_inputs_and_scoped_sources() {
    let case = WorkerTest::acquire(1).await;
    let source = r"
export function visualize() {return {kind:'needContext',token:'history',request:{position:'before',cursor:null,limit:1}};}
export function resumeContext(token,page) {
  if (token !== 'history' || page.anchorOrder !== '2' || page.exchanges.length !== 1 || !Object.isFrozen(page.exchanges[0].input)) throw new Error('bad context');
  const input = page.exchanges[0].input;
  if (input.request.headers.length || input.request.body != null) throw new Error('undeclared related input');
  return {kind:'needInput',token:'related-bytes',reads:[{sourceId:input.response.body.sourceId,offset:'0',maxBytes:4}]};
}
export function resume(token,pages) { return {kind:'document',document:{title:'Related bytes',status:'complete',presentation:'tree',roots:[{id:'value',name:'Value',value:{kind:'integer',value:String(pages[0].bytes[0])},spans:[{sourceId:pages[0].sourceId,offset:'0',length:'4'}]}]}}; }
";
    let original = case.snapshot(source);
    let mut manifest = original.manifest.clone();
    manifest.visualizers[0].context = Some(Context {
        headers: vec![HeaderPredicate {
            direction: Direction::Request,
            name: "x-kind".into(),
            test: HeaderTest::Present,
        }],
        max_exchanges: 2,
        look_ahead: false,
    });
    let runner = start(Snapshot::new(manifest, original.files).unwrap()).unwrap();
    assert!(matches!(
        runner
            .invoke(Invocation::Visualize {
                input: Box::new(input())
            })
            .await
            .unwrap(),
        VisualizationStep::NeedContext { .. }
    ));
    let mut related = input();
    related
        .response
        .as_mut()
        .unwrap()
        .body
        .as_mut()
        .unwrap()
        .source_id = "related-body".into();
    assert!(matches!(
        runner
            .invoke(Invocation::ResumeContext {
                token: "history".into(),
                page: ContextPage {
                    anchor_order: "2".into(),
                    exchanges: vec![ContextExchange {
                        order: "1".into(),
                        input: related
                    }],
                    next_cursor: None,
                    status: ContextStatus::Complete
                }
            })
            .await
            .unwrap(),
        VisualizationStep::NeedInput { .. }
    ));
    let step = runner
        .invoke(Invocation::Resume {
            token: "related-bytes".into(),
            pages: vec![BytePage {
                source_id: "related-body".into(),
                offset: "0".into(),
                bytes: vec![7, 8, 9, 10],
            }],
        })
        .await
        .unwrap();
    let VisualizationStep::Document { document } = step else {
        panic!("document required")
    };
    assert_eq!(document.roots[0].value, Some(Value::Integer("7".into())));
    runner.stop();
    assert_eq!(
        start(case.snapshot(source))
            .unwrap()
            .invoke(Invocation::Visualize {
                input: Box::new(input())
            })
            .await
            .unwrap_err()
            .kind,
        FailureKind::Validation
    );
}

#[tokio::test]
async fn relative_javascript_modules_execute_after_capability_restrictions_and_projection() {
    let case = WorkerTest::acquire(1).await;
    let source = r"
import {title} from './helper.mjs';
if (typeof Deno !== 'undefined' || typeof fetch !== 'undefined' || typeof WebSocket !== 'undefined' || typeof WebAssembly !== 'undefined' || typeof setTimeout !== 'undefined') throw new Error('ambient authority');
export {visualize};
function visualize(input) {
  const value = input;
  if (value.request.headers.length || value.request.body != null) throw new Error('undeclared input');
  let denied = false;
  try { (()=>0).constructor('return 1')(); } catch { denied = true; }
  if (!denied) throw new Error('string generation available');
  return {kind:'document',document:{title,status:'complete',presentation:'tree',roots:[]}};
}
";
    let runner = start(case.snapshot(source)).unwrap();
    let step = runner
        .invoke(Invocation::Visualize {
            input: Box::new(input()),
        })
        .await
        .unwrap();
    let VisualizationStep::Document { document } = step else {
        panic!("document required");
    };
    assert_eq!(document.title, "Structured view");
    runner.stop();
    assert!(runner.is_stopped());
}

#[tokio::test]
async fn cyclic_static_graphs_preserve_module_identity_live_bindings_and_evaluation_order() {
    let case = WorkerTest::acquire(1).await;
    let shared = r"
globalThis.order = ['shared'];
export const identity = {};
export let counter = 0;
export function next() { return ++counter; }
";
    let left = r"
import {identity, next} from './shared.mjs';
import {rightName} from './right.mjs';
globalThis.order.push('left');
export {identity, next};
export function leftName() { return 'left'; }
export function readRight() { return rightName(); }
";
    let right = r"
import {leftName} from './left.mjs';
import {identity} from './shared.mjs';
globalThis.order.push('right');
export {identity};
export function rightName() { return leftName() + '-right'; }
";
    let source = r"
import * as left from './left.mjs';
import * as right from './right.mjs';
import {identity, counter} from './nested/../shared.mjs';
globalThis.order.push('main');
export function visualize() {
  if (identity !== left.identity || identity !== right.identity) throw new Error('module instantiated twice');
  const next = left.next();
  if (counter !== next) throw new Error('export lost its live binding');
  return {kind:'document',document:{title:globalThis.order.join(',') + ':' + counter + ':' + left.readRight(),status:'complete',presentation:'tree',roots:[]}};
}
";
    let runner = start(case.snapshot_with_modules(
        source,
        &[
            ("src/shared.mjs", shared),
            ("src/left.mjs", left),
            ("src/right.mjs", right),
        ],
    ))
    .unwrap();
    for counter in 1..=2 {
        let VisualizationStep::Document { document } = runner
            .invoke(Invocation::Visualize {
                input: Box::new(input()),
            })
            .await
            .unwrap()
        else {
            panic!("document required");
        };
        assert_eq!(
            document.title,
            format!("shared,right,left,main:{counter}:left-right")
        );
    }
}

#[tokio::test]
async fn dependency_initializers_cannot_generate_code_and_can_await_resolved_promises() {
    let case = WorkerTest::acquire(1).await;
    let dependency = r"
for (const name of ['Function', 'eval', 'fetch', 'Deno', 'process', 'require', 'WebAssembly', 'setTimeout', 'queueMicrotask']) {
  if (globalThis[name] !== undefined) throw new Error('ambient authority before entry');
}
for (const constructor of [
  (() => 0).constructor,
  (async () => 0).constructor,
  (function* () {}).constructor,
  (async function* () {}).constructor,
]) {
  let denied = false;
  try { constructor('return 1'); } catch { denied = true; }
  if (!denied) throw new Error('dependency string generation available');
}
export const initialized = await Promise.resolve('ready');
";
    let source = r"
import {initialized} from './restricted.mjs';
export function visualize() {
  return {kind:'document',document:{title:initialized,status:'complete',presentation:'tree',roots:[]}};
}
";
    let runner =
        start(case.snapshot_with_modules(source, &[("src/restricted.mjs", dependency)])).unwrap();
    let VisualizationStep::Document { document } = runner
        .invoke(Invocation::Visualize {
            input: Box::new(input()),
        })
        .await
        .unwrap()
    else {
        panic!("document required");
    };
    assert_eq!(document.title, "ready");
}

#[tokio::test]
async fn rejected_top_level_await_fails_extension_initialization() {
    let case = WorkerTest::acquire(1).await;
    let source = format!(
        "await Promise.reject(new Error('initialization rejected')); \
         export function visualize(){{return {DOCUMENT};}}"
    );
    assert_eq!(
        start(case.snapshot(&source))
            .err()
            .expect("a rejected module must not become ready")
            .kind,
        FailureKind::Exception
    );
}

#[tokio::test]
async fn authored_exceptions_keep_details_separate_from_static_status() {
    let case = WorkerTest::acquire(1).await;
    let source = "function fail(){throw new Error('developer detail', {cause: new TypeError('cause')});} export function visualize(){return fail();}";
    let runner = start(case.snapshot(source)).unwrap();
    for _ in 0..2 {
        let failure = runner
            .invoke(Invocation::Visualize {
                input: Box::new(input()),
            })
            .await
            .unwrap_err();
        assert_eq!(failure.message, "The visualizer operation failed");
        let diagnostic = failure.exception.unwrap();
        assert!(diagnostic.is_bounded());
        assert_eq!(diagnostic.exception.message, "developer detail");
        assert_eq!(diagnostic.causes[0].message, "cause");
        assert_eq!(diagnostic.exception.frames[0].function, "fail");
        assert!(!runner.is_stopped());
    }
}

#[tokio::test]
async fn console_streams_survive_invalid_output_throw_and_worker_timeout() {
    let case = WorkerTest::acquire(1).await;
    let source = format!(
        "console.info('initializer'); let count=0; export function visualize(){{ console.log('before',++count); console.trace('trace'); if(count===2) throw new Error('detail'); if(count===3) return {{bad:true}}; if(count===4) for(let i=0;i<1000;i++) console.warn('flood'.repeat(512)); if(count===6) while(true){{}} return {DOCUMENT}; }}"
    );
    let runner = start(case.snapshot(&source)).unwrap();
    for operation in 1..=6 {
        let result = runner
            .invoke(Invocation::Visualize {
                input: Box::new(input()),
            })
            .await;
        if matches!(operation, 2 | 3 | 6) {
            let error = result.unwrap_err();
            if operation == 6 {
                assert_eq!(error.kind, FailureKind::Timeout);
            }
            assert_ne!(error.logs, Vec::new());
        } else {
            result.unwrap();
        }
        let logs = runner.logs();
        let call = logs.last().unwrap();
        assert!(call.is_bounded());
        assert_eq!(call.context.callback, "visualize");
        assert_eq!(call.records[0].text, format!("before {operation}"));
        assert!(
            call.records[1].frames[0]
                .generated
                .as_ref()
                .unwrap()
                .source
                .ends_with("src/main.js")
        );
        assert_eq!(call.incomplete, operation == 6);
        if operation == 4 {
            assert!(call.dropped > 0);
        }
    }
    let source = "console.error('startup detail'); throw new Error('failed'); export function visualize(){return null;}";
    let error = start(case.snapshot(source)).err().unwrap();
    assert_eq!(error.logs[0].records[0].text, "startup detail");
    assert!(!error.logs[0].incomplete);
    let artifact = error.exception.as_ref().unwrap().artifact.as_ref().unwrap();
    assert_eq!(Some(artifact), error.logs[0].context.artifact.as_ref());
    let frame = error
        .exception
        .as_ref()
        .unwrap()
        .exception
        .frames
        .iter()
        .find_map(|frame| frame.generated.as_ref())
        .unwrap();
    let source_page = transmog_extensions::diagnostic_sources::read(
        artifact,
        &frame.source,
        frame.line,
        frame.column,
    )
    .unwrap();
    assert!(
        source_page
            .lines
            .iter()
            .any(|line| line.text.contains("startup detail"))
    );
    assert!(
        transmog_extensions::diagnostic_sources::read(artifact, "transmog:extension-invoke", 1, 1)
            .is_none()
    );
}

#[tokio::test]
async fn console_history_eviction_and_clear_keep_the_worker_globals_intact() {
    let case = WorkerTest::acquire(1).await;
    let source = format!(
        "console.info('initializer'); let count=0; export function visualize(){{console.log(++count);return {DOCUMENT};}}"
    );
    let runner = start(case.snapshot(&source)).unwrap();
    for _ in 0..10 {
        runner
            .invoke(Invocation::Visualize {
                input: Box::new(input()),
            })
            .await
            .unwrap();
    }
    let history = runner.logs();
    assert_eq!(history.len(), 9);
    assert_eq!(runner.log_runs_omitted(), 2);
    assert_eq!(history[1].records[0].text, "3");
    assert_eq!(history.last().unwrap().records[0].text, "10");
    runner.clear_logs();
    assert_eq!(runner.logs(), Vec::new());
    assert_eq!(runner.log_runs_omitted(), 0);
    runner
        .invoke(Invocation::Visualize {
            input: Box::new(input()),
        })
        .await
        .unwrap();
    assert_eq!(runner.logs()[0].records[0].text, "11");
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // One conformance table keeps every continuation's real grant setup visible.
async fn continuation_and_live_exceptions_keep_imported_module_frames() {
    let case = WorkerTest::acquire(1).await;
    for handler in [
        "resume",
        "resumeContext",
        "resumeDecoded",
        "expand",
        "onTraffic",
    ] {
        let initial = match handler {
            "resume" => {
                "{kind:'needInput',token:'pending',reads:[{sourceId:input.response.body.sourceId,offset:'0',maxBytes:4}]}"
            }
            "resumeContext" => {
                "{kind:'needContext',token:'pending',request:{position:'before',cursor:null,limit:1}}"
            }
            "resumeDecoded" => {
                "{kind:'needDecoded',token:'pending',sourceId:input.response.body.sourceId}"
            }
            _ => DOCUMENT,
        };
        let source = format!(
            "import {{fail}} from './fail.mjs'; export function visualize(input){{return {initial};}} export function {handler}(){{return fail();}}"
        );
        let mut snapshot = case.snapshot_with_modules(
            &source,
            &[(
                "src/fail.mjs",
                "export function fail(){throw new Error('continuation detail');}",
            )],
        );
        let visualizer = &mut snapshot.manifest.visualizers[0];
        visualizer.context = Some(Context {
            headers: vec![HeaderPredicate {
                direction: Direction::Request,
                name: "x-kind".into(),
                test: HeaderTest::Present,
            }],
            max_exchanges: 2,
            look_ahead: false,
        });
        visualizer
            .inputs
            .response
            .headers
            .push("content-encoding".into());
        visualizer.inputs.response.decode_http_content = true;
        visualizer.live_updates = (handler == "onTraffic").then(|| LiveUpdates {
            events: vec![Direction::Response],
            body_progress: false,
        });
        let runner = start(Snapshot::new(snapshot.manifest, snapshot.files).unwrap()).unwrap();
        runner
            .invoke(Invocation::Visualize {
                input: Box::new(input()),
            })
            .await
            .unwrap();
        let call = match handler {
            "resume" => Invocation::Resume {
                token: "pending".into(),
                pages: vec![BytePage {
                    source_id: "response-body".into(),
                    offset: "0".into(),
                    bytes: vec![1, 2, 3, 4],
                }],
            },
            "resumeContext" => Invocation::ResumeContext {
                token: "pending".into(),
                page: ContextPage {
                    anchor_order: "1".into(),
                    exchanges: vec![],
                    next_cursor: None,
                    status: ContextStatus::Complete,
                },
            },
            "resumeDecoded" => Invocation::ResumeDecoded {
                token: "pending".into(),
                result: HttpDecodeResult::Unavailable {
                    reason: DecodeFailure::Incomplete,
                },
            },
            "expand" => Invocation::Expand {
                token: "pending".into(),
            },
            _ => Invocation::Traffic {
                events: vec![TrafficEvent {
                    sequence: "1".into(),
                    exchange_id: input().exchange_id,
                    direction: Direction::Response,
                    phase: TrafficPhase::BodyCompleted,
                    revision: input().generation,
                    input: input(),
                }],
                missed_hints: "0".into(),
            },
        };
        let failure = runner.invoke(call).await.unwrap_err();
        assert_eq!(
            failure.kind,
            FailureKind::Exception,
            "{handler}: {failure:?}"
        );
        let diagnostic = failure.exception.unwrap();
        assert!(diagnostic.is_bounded());
        assert_eq!(diagnostic.exception.message, "continuation detail");
        assert_eq!(diagnostic.exception.frames[0].function, "fail");
        assert!(
            diagnostic.exception.frames[0]
                .generated
                .as_ref()
                .unwrap()
                .source
                .ends_with("/src/fail.mjs")
        );
        assert_eq!(diagnostic.exception.frames[1].function, handler);
        assert!(!runner.is_stopped());
    }
}

#[tokio::test]
async fn declared_package_source_maps_are_optional_bounded_and_inventory_bound() {
    let case = WorkerTest::acquire(1).await;
    let source = "export function visualize(){throw new Error('mapped');}";
    let valid = r#"{"version":3,"sources":["../src/original.ts"],"sourcesContent":["throw new Error('mapped')"],"names":[],"mappings":"AAAA"}"#;
    for (map, mapped) in [(valid, true), ("not a source map", false)] {
        let mut snapshot = case.snapshot_with_modules(source, &[("maps/main.map", map)]);
        snapshot.manifest.source_maps = Some(SourceMaps {
            version: 1,
            modules: BTreeMap::from([("src/main.js".into(), "maps/main.map".into())]),
        });
        let snapshot = Snapshot::new(snapshot.manifest, snapshot.files).unwrap();
        let runner = start(snapshot).unwrap();
        let failure = runner
            .invoke(Invocation::Visualize {
                input: Box::new(input()),
            })
            .await
            .unwrap_err();
        let diagnostic = failure.exception.unwrap();
        let frame = &diagnostic.exception.frames[0];
        assert!(
            frame
                .generated
                .as_ref()
                .unwrap()
                .source
                .ends_with("src/main.js")
        );
        if mapped {
            assert_eq!(
                frame.original.as_ref().unwrap().source,
                "file:///transmog-extension/src/original.ts"
            );
            assert!(frame.mapping_issue.is_none());
        } else {
            assert!(frame.original.is_none());
            assert!(frame.mapping_issue.is_some());
        }
        assert!(!runner.is_stopped());
    }
}

#[tokio::test]
async fn package_parse_errors_retain_the_native_module_position() {
    let case = WorkerTest::acquire(1).await;
    let source = "export function visualize(){\n  const value = ;\n}";
    let failure = start(case.snapshot(source))
        .err()
        .expect("invalid package JavaScript");
    assert_eq!(failure.message, "JavaScript parsing failed");
    let diagnostic = failure.exception.unwrap();
    assert!(diagnostic.is_bounded());
    let location = diagnostic.exception.frames[0].generated.as_ref().unwrap();
    assert_eq!(location.source, "file:///transmog-extension/src/main.js");
    assert_eq!((location.line, location.column), (2, 17));
}

#[tokio::test]
async fn unsettled_top_level_await_never_becomes_ready_and_remains_cancelable() {
    let case = WorkerTest::acquire(1).await;
    let source =
        format!("await new Promise(() => {{}}); export function visualize(){{return {DOCUMENT};}}");
    let started = std::time::Instant::now();
    let result = Runner::start_cancellable(
        &HostConfig {
            executable: support::host_executable().into(),
        },
        case.snapshot(&source),
        "view",
        || started.elapsed() >= std::time::Duration::from_millis(150),
    );
    assert!(result.is_err(), "an unsettled module must not become ready");
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    // A failed or canceled module must leave the next activation usable.
    let runner = start(case.snapshot(&format!(
        "export function visualize(){{return {DOCUMENT};}}"
    )))
    .unwrap();
    runner.stop();
}

#[tokio::test]
async fn queued_microtasks_run_before_the_next_extension_invocation() {
    let case = WorkerTest::acquire(1).await;
    let source = r"
let calls = 0;
let completed = 0;
export function visualize() {
  if (completed !== calls) throw new Error('queued microtask was not processed');
  calls++;
  Promise.resolve().then(() => completed++);
  return {kind:'document',document:{title:calls + ':' + completed,status:'complete',presentation:'tree',roots:[]}};
}
";
    let runner = start(case.snapshot(source)).unwrap();
    for calls in 1..=3 {
        let VisualizationStep::Document { document } = runner
            .invoke(Invocation::Visualize {
                input: Box::new(input()),
            })
            .await
            .unwrap()
        else {
            panic!("document required");
        };
        assert_eq!(document.title, format!("{calls}:{}", calls - 1));
    }
}

#[tokio::test]
async fn unhandled_promise_rejections_fail_extension_initialization() {
    let case = WorkerTest::acquire(1).await;
    let source = format!(
        "Promise.reject(new Error('unhandled initialization')); \
         export function visualize(){{return {DOCUMENT};}}"
    );
    assert_eq!(
        start(case.snapshot(&source))
            .err()
            .expect("an unhandled rejection must not become ready")
            .kind,
        FailureKind::Exception
    );
}

#[tokio::test]
async fn handled_rejections_are_allowed_and_unhandled_rejections_surface_before_the_next_call() {
    let case = WorkerTest::acquire(1).await;
    let source = r"
let calls = 0;
let handled = 0;
Promise.reject(new Error('handled initialization')).catch(() => handled++);
export function visualize() {
  calls++;
  if (calls === 1) Promise.reject(new Error('handled callback')).catch(() => handled++);
  if (calls === 2) Promise.reject(new Error('unhandled callback'));
  return {kind:'document',document:{title:calls + ':' + handled,status:'complete',presentation:'tree',roots:[]}};
}
";
    let runner = start(case.snapshot(source)).unwrap();
    for expected in ["1:1", "2:2"] {
        let VisualizationStep::Document { document } = runner
            .invoke(Invocation::Visualize {
                input: Box::new(input()),
            })
            .await
            .unwrap()
        else {
            panic!("document required");
        };
        assert_eq!(document.title, expected);
    }
    assert_eq!(
        runner
            .invoke(Invocation::Visualize {
                input: Box::new(input()),
            })
            .await
            .unwrap_err()
            .kind,
        FailureKind::Exception
    );
    let VisualizationStep::Document { document } = runner
        .invoke(Invocation::Visualize {
            input: Box::new(input()),
        })
        .await
        .unwrap()
    else {
        panic!("document required");
    };
    assert_eq!(document.title, "3:2");
}

#[tokio::test]
async fn promises_and_thenables_are_rejected_without_poisoning_the_extension() {
    let case = WorkerTest::acquire(1).await;
    for result in [
        format!("Promise.resolve({DOCUMENT})"),
        "{then() {}}".to_owned(),
    ] {
        let source = format!(
            "let calls = 0; export function visualize(){{ \
             if (++calls === 1) return {result}; return {DOCUMENT}; }}"
        );
        let runner = start(case.snapshot(&source)).unwrap();
        assert_eq!(
            runner
                .invoke(Invocation::Visualize {
                    input: Box::new(input()),
                })
                .await
                .unwrap_err()
                .kind,
            FailureKind::Exception
        );
        assert!(matches!(
            runner
                .invoke(Invocation::Visualize {
                    input: Box::new(input()),
                })
                .await
                .unwrap(),
            VisualizationStep::Document { .. }
        ));
    }
}

#[tokio::test]
async fn large_modules_and_repeated_allocations_keep_the_engine_available() {
    let case = WorkerTest::acquire(1).await;
    let source = format!(
        "const payload = '{}'; let calls = 0; \
         export function visualize(){{ \
           const scratch = new Array(400_000).fill(payload.length); \
           if(scratch[399_999] !== 262_144) throw new Error('corrupt allocation'); \
           return {{kind:'document',document:{{title:String(++calls),status:'complete',presentation:'tree',roots:[]}}}}; \
         }}",
        "x".repeat(262_144)
    );
    let runner = start(case.snapshot(&source)).unwrap();
    for calls in 1..=24 {
        let VisualizationStep::Document { document } = runner
            .invoke(Invocation::Visualize {
                input: Box::new(input()),
            })
            .await
            .unwrap()
        else {
            panic!("document required");
        };
        assert_eq!(document.title, calls.to_string());
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn native_arraybuffer_memory_is_bounded_without_affecting_another_extension() {
    let case = WorkerTest::acquire(1).await;
    let good = format!("export function visualize(){{return {DOCUMENT};}}");
    let healthy = start(case.snapshot(&good)).unwrap();
    let source = format!(
        "export function visualize(){{ \
         const bytes=new Uint8Array(256*1024*1024); bytes.fill(165); return {DOCUMENT}; }}"
    );
    // This 176 MiB native process cap covers backing stores outside V8's heap.
    let runner = start(case.snapshot_with_limits(&source, 16 * 1024 * 1024, 2_000)).unwrap();
    let failure = runner
        .invoke(Invocation::Visualize {
            input: Box::new(input()),
        })
        .await
        .unwrap_err();
    assert_ne!(
        failure.kind,
        FailureKind::Timeout,
        "the allocation must hit the native limit before its deadline"
    );
    assert!(matches!(
        healthy
            .invoke(Invocation::Visualize {
                input: Box::new(input()),
            })
            .await
            .unwrap(),
        VisualizationStep::Document { .. }
    ));
}

#[tokio::test]
async fn recursively_queued_initialization_promises_remain_cancelable() {
    let case = WorkerTest::acquire(1).await;
    let source = format!(
        "function repeat(){{Promise.resolve().then(repeat);}} Promise.resolve().then(repeat); \
         export function visualize(){{return {DOCUMENT};}}"
    );
    let started = std::time::Instant::now();
    let result = Runner::start_cancellable(
        &HostConfig {
            executable: support::host_executable().into(),
        },
        case.snapshot(&source),
        "view",
        || started.elapsed() >= std::time::Duration::from_millis(150),
    );
    assert!(
        result.is_err(),
        "an endlessly draining queue must not become ready"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
}

#[tokio::test]
async fn recursively_queued_callback_promises_are_contained_before_the_next_handler() {
    let case = WorkerTest::acquire(1).await;
    let source = format!(
        "function repeat(){{Promise.resolve().then(repeat);}} \
         export function visualize(){{Promise.resolve().then(repeat);return {DOCUMENT};}}"
    );
    let runner = start(case.snapshot_with_limits(&source, 64 * 1024 * 1024, 75)).unwrap();
    assert!(matches!(
        runner
            .invoke(Invocation::Visualize {
                input: Box::new(input()),
            })
            .await
            .unwrap(),
        VisualizationStep::Document { .. }
    ));
    assert_eq!(
        runner
            .invoke(Invocation::Visualize {
                input: Box::new(input()),
            })
            .await
            .unwrap_err()
            .kind,
        FailureKind::Timeout
    );
    assert!(runner.is_stopped());
}

#[tokio::test]
async fn hostile_output_and_exception_getters_do_not_poison_later_extension_calls() {
    let case = WorkerTest::acquire(1).await;
    for hostile in [
        "return {get then() {throw new Error('then getter');}};",
        "return new Proxy({}, {get() {throw new Error('proxy getter');}});",
        "return {toJSON() {throw new Proxy({}, {get() {throw new Error('diagnostic getter');}});}};",
    ] {
        let source = format!(
            "let calls=0; export function visualize() {{ \
             if(++calls===1) {{ {hostile} }} return {DOCUMENT}; }}"
        );
        let runner = start(case.snapshot(&source)).unwrap();
        assert_eq!(
            runner
                .invoke(Invocation::Visualize {
                    input: Box::new(input()),
                })
                .await
                .unwrap_err()
                .kind,
            FailureKind::Exception,
            "hostile case: {hostile}"
        );
        assert!(matches!(
            runner
                .invoke(Invocation::Visualize {
                    input: Box::new(input()),
                })
                .await
                .unwrap(),
            VisualizationStep::Document { .. }
        ));
    }
}

#[tokio::test]
async fn serialization_and_exception_diagnostics_remain_under_the_extension_deadline() {
    let case = WorkerTest::acquire(1).await;
    for hostile in [
        "return {get then() {while(true) {}}};",
        "return {toJSON() {while(true) {}}};",
    ] {
        let source = format!("export function visualize() {{ {hostile} }}");
        let runner = start(case.snapshot_with_limits(&source, 64 * 1024 * 1024, 75)).unwrap();
        assert_eq!(
            runner
                .invoke(Invocation::Visualize {
                    input: Box::new(input()),
                })
                .await
                .unwrap_err()
                .kind,
            FailureKind::Timeout,
            "hostile case: {hostile}"
        );
        assert!(runner.is_stopped());
        assert!(
            runner
                .invoke(Invocation::Visualize {
                    input: Box::new(input()),
                })
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn abandoning_a_polled_invocation_keeps_the_extension_watchdog_active() {
    let case = WorkerTest::acquire(1).await;
    let source = "export function visualize() {while(true) {}}";
    let runner = start(case.snapshot_with_limits(source, 64 * 1024 * 1024, 75)).unwrap();
    let mut pending = Box::pin(runner.invoke(Invocation::Visualize {
        input: Box::new(input()),
    }));
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(pending.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    drop(pending);
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    assert!(
        runner.is_stopped(),
        "canceling the caller must retain containment"
    );
    assert_eq!(
        runner
            .invoke(Invocation::Visualize {
                input: Box::new(input()),
            })
            .await
            .unwrap_err()
            .kind,
        FailureKind::Unavailable
    );
}

#[tokio::test]
async fn static_import_metadata_cannot_select_another_executable_language() {
    let case = WorkerTest::acquire(1).await;
    for attributes in [
        "{type:'json'}",
        "{type:'javascript'}",
        "{type:''}",
        "{type:'json',type:'javascript'}",
    ] {
        let source = format!(
            "import {{title}} from './helper.mjs' with {attributes}; \
             export function visualize(){{return {DOCUMENT};}}"
        );
        let Err(failure) = start(case.snapshot(&source)) else {
            panic!("typed import became executable: {attributes}");
        };
        assert_eq!(failure.kind, FailureKind::Validation);
    }
    let source = r"
import {title} from './helper.mjs' with {transmog:'opaque metadata'};
export function visualize() {
  for (const value of [Symbol('specifier'), {toString() {throw new Error('coercion');}}]) {
    let denied=false;
    try {import.meta.resolve(value);} catch {denied=true;}
    if(!denied) throw new Error('invalid specifier accepted');
  }
  if(import.meta.resolve('./helper.mjs') !== 'file:///transmog-extension/src/helper.mjs') throw new Error('resolver poisoned');
  return {kind:'document',document:{title,status:'complete',presentation:'tree',roots:[]}};
}
";
    let runner = start(case.snapshot(source)).unwrap();
    let VisualizationStep::Document { document } = runner
        .invoke(Invocation::Visualize {
            input: Box::new(input()),
        })
        .await
        .unwrap()
    else {
        panic!("document required");
    };
    assert_eq!(document.title, "Structured view");
}

#[tokio::test]
async fn commonjs_and_non_synchronous_named_handlers_are_rejected() {
    let case = WorkerTest::acquire(1).await;
    for source in [
        "module.exports = {visualize() {}};",
        "exports.visualize = function() {};",
        "function visualize() {}",
        "async function render() {} export {render as visualize};",
        "function* render() {} export {render as visualize};",
        "const render = () => ({}); export {render as visualize};",
        "function visualize() {} async function next() {} export {visualize, next as resume};",
        "export function visualize() {} function* next() {} export {next as expand};",
        "export function visualize() {} async function next() {} export {next as onTraffic};",
        "export {title as visualize} from './helper.mjs';",
    ] {
        assert_eq!(
            start(case.snapshot(source)).err().unwrap().kind,
            FailureKind::Validation,
            "accepted unsupported handlers: {source}"
        );
    }
}
#[tokio::test]
async fn byte_continuations_are_authorized_and_their_results_are_host_validated() {
    let case = WorkerTest::acquire(1).await;
    let source = r"
export function visualize(input) {return {kind:'needInput',token:'body',reads:[{sourceId:'response-body',offset:'0',maxBytes:4}]};}
export function resume(token,pages) { return {kind:'document',document:{title:'Bytes',status:'complete',presentation:'tree',roots:[{id:'sum',name:'Sum',value:{kind:'integer',value:String(pages[0].bytes.reduce((a,b)=>a+b,0))},spans:[{sourceId:'response-body',offset:'0',length:'4'}]}]}}; }
";
    let runner = start(case.snapshot(source)).unwrap();
    assert!(matches!(
        runner
            .invoke(Invocation::Visualize {
                input: Box::new(input())
            })
            .await
            .unwrap(),
        VisualizationStep::NeedInput { .. }
    ));
    let step = runner
        .invoke(Invocation::Resume {
            token: "body".into(),
            pages: vec![BytePage {
                source_id: "response-body".into(),
                offset: "0".into(),
                bytes: vec![1, 2, 3, 4],
            }],
        })
        .await
        .unwrap();
    let VisualizationStep::Document { document } = step else {
        panic!("document required");
    };
    assert_eq!(document.roots[0].value, Some(Value::Integer("10".into())));
}
#[tokio::test]
async fn undeclared_source_read_and_forged_document_source_are_rejected() {
    let case = WorkerTest::acquire(1).await;
    let source = "export function visualize() {return {kind:'needInput',token:'bad',reads:[{sourceId:'forbidden-request',offset:'0',maxBytes:1}]};}";
    let runner = start(case.snapshot(source)).unwrap();
    assert_eq!(
        runner
            .invoke(Invocation::Visualize {
                input: Box::new(input())
            })
            .await
            .unwrap_err()
            .kind,
        FailureKind::Validation
    );
    let source = "export function visualize(){return {kind:'document',document:{title:'Bad',status:'complete',presentation:'tree',roots:[{id:'bad',name:'Bad',spans:[{sourceId:'not-granted',offset:'0',length:'1'}]}]}};}";
    let runner = start(case.snapshot(source)).unwrap();
    assert_eq!(
        runner
            .invoke(Invocation::Visualize {
                input: Box::new(input())
            })
            .await
            .unwrap_err()
            .kind,
        FailureKind::Validation
    );
}
#[tokio::test]
async fn imports_cannot_resolve_network_filesystem_or_another_package() {
    let case = WorkerTest::acquire(1).await;
    for dependency in [
        "https://example.invalid/script.js",
        "file:///C:/outside.js",
        "../../outside.js",
        "node:fs",
    ] {
        let source = format!(
            "import {{value}} from '{dependency}'; export function visualize(){{return {DOCUMENT};}}"
        );
        let Err(error) = start(case.snapshot(&source)) else {
            panic!("external import accepted");
        };
        assert_eq!(error.kind, FailureKind::Validation);
    }
    let source = "export function visualize(){return import('https://example.invalid/code');}";
    let Err(error) = start(case.snapshot(source)) else {
        panic!("dynamic import accepted");
    };
    assert_eq!(error.kind, FailureKind::Validation);
}

#[tokio::test]
async fn typescript_and_non_javascript_dependencies_are_not_transpiled() {
    let case = WorkerTest::acquire(1).await;
    let typed = format!("export function visualize(input: unknown){{return {DOCUMENT};}}");
    assert_eq!(
        start(case.snapshot(&typed)).err().unwrap().kind,
        FailureKind::Validation
    );
    let source = format!(
        "import {{title}} from './author.ts'; export function visualize(){{return {DOCUMENT};}}"
    );
    let mut candidate = case.snapshot(&source);
    let bytes = b"export const title = 'This is inert authoring source';";
    candidate.manifest.files.push(Payload {
        path: "src/author.ts".into(),
        bytes: Some(bytes.len() as u64),
        sha256: None,
    });
    candidate
        .files
        .insert("src/author.ts".into(), Arc::<[u8]>::from(bytes.as_slice()));
    let candidate = Snapshot::new(candidate.manifest, candidate.files).unwrap();
    assert_eq!(
        start(candidate).err().unwrap().kind,
        FailureKind::Validation
    );
}
#[tokio::test]
async fn infinite_loop_times_out_and_unload_is_independent_between_instances() {
    let case = WorkerTest::acquire(1).await;
    let source = "export function visualize(){while(true){}}";
    let runner = start(case.snapshot(source)).unwrap();
    assert_eq!(
        runner
            .invoke(Invocation::Visualize {
                input: Box::new(input())
            })
            .await
            .unwrap_err()
            .kind,
        FailureKind::Timeout
    );
    assert!(runner.is_stopped());
    let good = format!("export function visualize(){{return {DOCUMENT};}}");
    let first = start(case.snapshot(&good)).unwrap();
    let second = start(case.snapshot(&good)).unwrap();
    first.stop();
    assert!(
        first
            .invoke(Invocation::Visualize {
                input: Box::new(input())
            })
            .await
            .is_err()
    );
    assert!(
        second
            .invoke(Invocation::Visualize {
                input: Box::new(input())
            })
            .await
            .is_ok()
    );
}
#[tokio::test]
async fn helper_refuses_an_unsandboxed_launch() {
    let _case = WorkerTest::acquire(1).await;
    for args in [
        vec!["--extension"],
        vec!["--extension", "--sandboxed"],
        vec!["--extension", "--sandboxed", "--development"],
    ] {
        let result = std::process::Command::new(support::host_executable())
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(72), "arguments: {args:?}");
    }
}

#[tokio::test]
async fn production_worker_quotas_reject_excess_and_recover_released_capacity() {
    let case = WorkerTest::acquire(worker_tests::PARALLEL_TESTS).await;
    let source = format!("export function visualize(){{return {DOCUMENT};}}");
    let snapshot = case.snapshot_with_limits(&source, 16 * 1024 * 1024, 1_000);
    let mut other_manifest = snapshot.manifest.clone();
    other_manifest.id = format!("{}.other", case.package());
    let other = Snapshot::new(other_manifest, snapshot.files.clone()).unwrap();
    let mut third_manifest = snapshot.manifest.clone();
    third_manifest.id = format!("{}.third", case.package());
    let third = Snapshot::new(third_manifest, snapshot.files.clone()).unwrap();

    let first = (0..8)
        .map(|_| start(snapshot.clone()).unwrap())
        .collect::<Vec<_>>();
    let error = start(snapshot.clone()).err().unwrap();
    assert_eq!(error.kind, FailureKind::Limit);
    assert_eq!(
        error.message,
        "This extension is using all its worker slots"
    );

    let second = (0..8)
        .map(|_| start(other.clone()).unwrap())
        .collect::<Vec<_>>();
    let error = start(third.clone()).err().unwrap();
    assert_eq!(error.kind, FailureKind::Limit);
    assert_eq!(error.message, "All visualizer worker slots are in use");

    // Retain the stopped handle: termination, rather than Arc destruction, must
    // release both the package slot and the global slot.
    first[0].stop();
    let replacement = start(snapshot).unwrap();
    assert_eq!(start(third.clone()).err().unwrap().kind, FailureKind::Limit);
    replacement.stop();
    let unrelated = start(third).unwrap();
    unrelated.stop();
    for runner in first.iter().chain(&second) {
        runner.stop();
    }
}

#[tokio::test]
async fn stopping_an_idle_worker_releases_slots_even_while_its_ui_handle_is_retained() {
    let case = WorkerTest::acquire(worker_tests::PARALLEL_TESTS).await;
    let source = format!("export function visualize(){{return {DOCUMENT};}}");
    let mut retained = Vec::new();
    for _ in 0..20 {
        let runner = start(case.snapshot(&source)).unwrap();
        runner.stop();
        retained.push(runner);
    }
    assert!(retained.iter().all(|r| r.is_stopped()));
}

#[tokio::test]
async fn forged_continuation_tokens_cannot_supply_unsolicited_body_pages() {
    let case = WorkerTest::acquire(1).await;
    let source = "export function visualize(){return {kind:'needInput',token:'right-token',reads:[{sourceId:'response-body',offset:'0',maxBytes:4}]};} export function resume(){throw new Error('must not run');}";
    let runner = start(case.snapshot(source)).unwrap();
    runner
        .invoke(Invocation::Visualize {
            input: Box::new(input()),
        })
        .await
        .unwrap();
    let error = runner
        .invoke(Invocation::Resume {
            token: "wrong-token".into(),
            pages: vec![BytePage {
                source_id: "response-body".into(),
                offset: "0".into(),
                bytes: vec![1, 2, 3, 4],
            }],
        })
        .await
        .unwrap_err();
    assert_eq!(error.kind, FailureKind::Protocol);
    assert!(runner.is_stopped());
}

#[tokio::test]
async fn canceling_initialization_terminates_top_level_code_without_waiting_for_startup_deadline() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let case = WorkerTest::acquire(1).await;
    let canceled = Arc::new(AtomicBool::new(false));
    let task_canceled = Arc::clone(&canceled);
    let source = format!("while(true){{}} export function visualize(){{return {DOCUMENT};}}");
    let snapshot = case.snapshot(&source);
    let started = std::time::Instant::now();
    let worker = std::thread::spawn(move || {
        Runner::start_cancellable(
            &HostConfig {
                executable: support::host_executable().into(),
            },
            snapshot,
            "view",
            || task_canceled.load(Ordering::Acquire),
        )
    });
    std::thread::sleep(std::time::Duration::from_millis(100));
    canceled.store(true, Ordering::Release);
    assert!(worker.join().unwrap().is_err());
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
}

#[tokio::test]
async fn cancellation_closes_an_already_ready_workers_idle_queue() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let case = WorkerTest::acquire(1).await;
    let calls = AtomicUsize::new(0);
    let started = std::time::Instant::now();
    let result = Runner::start_cancellable(
        &HostConfig {
            executable: support::host_executable().into(),
        },
        case.snapshot(&format!(
            "export function visualize(){{return {DOCUMENT};}}"
        )),
        "view",
        || {
            if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                return false;
            }
            // Give the initialized helper time to wait on its work queue before
            // cancellation reaches the supervisor's readiness check.
            std::thread::sleep(std::time::Duration::from_millis(500));
            true
        },
    );
    assert!(result.is_err());
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
}

const HTTP_SOURCE: &str = r"
let decodedId;
export function visualize(input) { return {kind:'needDecoded',sourceId:input.response.body.sourceId,token:'decode'}; }
export function resumeDecoded(token,result) {
  if(token!=='decode'||result.kind!=='ready'||!Object.isFrozen(result)||!Object.isFrozen(result.decoded.body))throw new Error('Invalid decode metadata');
  decodedId=result.decoded.body.sourceId;
  return {kind:'needInput',token:'decoded-bytes',reads:[{sourceId:decodedId,offset:'0',maxBytes:3}]};
}
export function resume(token,pages) {
  if(token!=='decoded-bytes'||!Object.isFrozen(pages[0].bytes))throw new Error('Invalid decoded page');
  return {kind:'document',document:{title:'HTTP decoded',status:'complete',presentation:'tree',roots:[{id:'text',name:'Decoded text',value:{kind:'string',value:String.fromCharCode(...pages[0].bytes)},spans:[{sourceId:decodedId,offset:'0',length:'3'}]}]}};
}
";
#[tokio::test]
async fn http_decoding_resumes_frozen_metadata_and_grants_only_requested_decoded_pages() {
    let case = WorkerTest::acquire(1).await;
    let denied = start(case.snapshot(HTTP_SOURCE)).unwrap();
    assert_eq!(
        denied
            .invoke(Invocation::Visualize {
                input: Box::new(input())
            })
            .await
            .unwrap_err()
            .kind,
        FailureKind::Validation
    );
    denied.stop();
    let snapshot = case.snapshot(HTTP_SOURCE);
    let mut manifest = snapshot.manifest;
    let access = &mut manifest.visualizers[0].inputs.response;
    access.headers.push("content-encoding".into());
    access.decode_http_content = true;
    let runner = start(Snapshot::new(manifest, snapshot.files).unwrap()).unwrap();
    let step = runner
        .invoke(Invocation::Visualize {
            input: Box::new(input()),
        })
        .await
        .unwrap();
    assert!(
        matches!(step,VisualizationStep::NeedDecoded { source_id,.. } if source_id=="response-body")
    );
    let decoded = DecodedBody {
        body: BodyReference {
            source_id: "decoded-native".into(),
            length: "3".into(),
            availability: "complete".into(),
        },
        parent: Span {
            source_id: "response-body".into(),
            offset: "0".into(),
            length: "4".into(),
        },
        codings: vec!["gzip".into()],
    };
    let step = runner
        .invoke(Invocation::ResumeDecoded {
            token: "decode".into(),
            result: HttpDecodeResult::Ready { decoded },
        })
        .await
        .unwrap();
    assert!(matches!(step, VisualizationStep::NeedInput { .. }));
    let step = runner
        .invoke(Invocation::Resume {
            token: "decoded-bytes".into(),
            pages: vec![BytePage {
                source_id: "decoded-native".into(),
                offset: "0".into(),
                bytes: b"ABC".to_vec(),
            }],
        })
        .await
        .unwrap();
    let VisualizationStep::Document { document } = step else {
        panic!("document required");
    };
    assert_eq!(document.roots[0].value, Some(Value::String("ABC".into())));
}
