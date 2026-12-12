//! Real images in the VM, base images' commands and applications:
//! images.json's cases, by `picobox_tests::cases`.

#[test]
fn images() {
    picobox_tests::cases::check(include_str!("images.json"), false);
}

#[test]
#[ignore = "slow"]
fn slow_images() {
    picobox_tests::cases::check(include_str!("images.json"), true);
}
