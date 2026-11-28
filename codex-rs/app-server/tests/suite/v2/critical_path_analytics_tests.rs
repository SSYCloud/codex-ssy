//! Verify Core capture reaches the existing analytics endpoint on terminal turns.


#[derive(Clone, Copy)]
enum Finish {
    Complete,
    Interrupt,
}

#[derive(Clone, Copy)]
enum Capture {
    Default,
    Enabled,
    Disabled,
}
