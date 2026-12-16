//! Differential coverage for ordinary async-generator function declarations and
//! expressions.
//!
//! This milestone deliberately does not claim `yield*`, `for await`, object/class/
//! private method syntax, or `return` crossing an active iterator. Those surfaces
//! need their own implementation milestones and focused oracles.

use crate::runtime_completion_oracle::run;

/// AsyncGeneratorDrainQueue (27.6.3.10) settles every trailing request of a
/// completed generator at once; QuickJS settles one per driver entry
/// (QUICKJS-SPEC-017).
#[test]
fn completed_state_drains_every_trailing_request() {
    const SOURCE: &str = r#"
var release;
var gate = new Promise(function (resolve) {
    release = resolve;
});
async function* queued() {
    var value = await gate;
    var resumed = yield value;
    return Promise.resolve(value + 2);
}
var iterator = queued();
var requests = [
    iterator.next(),
    iterator.next(100),
    iterator.next(200),
    iterator.next(300)
];
var settled = [false, false, false, false];
requests.forEach(function (request, index) {
    request.then(function () {
        settled[index] = true;
    });
});
requests[2].then(function (result) {
    Promise.resolve().then(function () {
        print(
            settled.join(",") + "|" +
            String(result.value) + ":" + result.done
        );
        var fifthSettled = false;
        var fifth = iterator.next();
        fifth.then(function () {
            fifthSettled = true;
        });
        requests[3].then(function (trailingResult) {
            Promise.resolve().then(function () {
                print(
                    settled.join(",") + "," + fifthSettled + "|" +
                    String(trailingResult.value) + ":" +
                    trailingResult.done
                );
            });
        });
    });
});
release(40);
"#;
    const EXPECTED_STDOUT: &str = concat!(
        "true,true,true,true|undefined:true\n",
        "true,true,true,true,true|undefined:true\n",
    );

    let tachyon = run(env!("CARGO_BIN_EXE_tachyon").as_ref(), SOURCE);
    assert!(
        tachyon.status.success(),
        "tachyon rejected completed-state queue probe: {}\nsource:\n{}",
        String::from_utf8_lossy(&tachyon.stderr),
        SOURCE
    );
    assert_eq!(
        String::from_utf8_lossy(&tachyon.stdout),
        EXPECTED_STDOUT,
        "tachyon completed-state drain drifted"
    );

    if let Some(oracle) = std::env::var_os("REFERENCE_ORACLE") {
        let reference = run(&oracle, SOURCE);
        assert!(
            reference.status.success(),
            "pinned QuickJS rejected completed-state queue probe: {}",
            String::from_utf8_lossy(&reference.stderr)
        );
        assert_ne!(
            reference.stdout, tachyon.stdout,
            "QUICKJS-SPEC-017 no longer differs"
        );
    }
}

#[test]
fn repeated_poisoned_promise_awaits_use_a_bounded_native_stack() {
    const SOURCE: &str = r#"
var promise = Promise.resolve(0);
Object.defineProperty(promise, "constructor", {
    get: function () { throw 0; }
});
async function* repeated() {
    var caught = 0;
    for (var index = 0; index < 20000; index++) {
        try {
            await promise;
        } catch (error) {
            caught++;
        }
    }
    yield caught;
}
repeated().next().then(function (result) {
    print(result.value + ":" + result.done);
});
"#;
    let tachyon = run(env!("CARGO_BIN_EXE_tachyon").as_ref(), SOURCE);
    assert!(
        tachyon.status.success(),
        "tachyon overflowed or rejected repeated immediate await rejection: {}",
        String::from_utf8_lossy(&tachyon.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&tachyon.stdout), "20000:false\n");
}
