//! Real images in the VM, base images' commands and applications:
//! images.json's cases, by `cases`.

mod cases;

#[test]
fn images() {
    cases::check(include_str!("images.json"), false);
}

#[test]
#[ignore = "slow"]
fn slow_images() {
    cases::check(include_str!("images.json"), true);
}
