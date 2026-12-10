// TEMPORARY (issue #1 Gate): deliberately broken test proving CI goes red.
// This file exists only on the scratch branch ci-red-check-issue-1 and
// must never land on main.
#[test]
fn deliberately_broken_for_ci_red_check() {
    panic!("intentional failure: verifying the CI workflow catches a broken test (issue #1 Gate)");
}
