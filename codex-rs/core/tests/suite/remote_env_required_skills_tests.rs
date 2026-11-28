//! Required environment skills gate model requests and stop applying after deselection.

#[derive(Clone, Copy)]
enum Availability {
    Available,
    Missing,
    Disabled,
    OtherEnvironment,
    FailedEnvironment,
}
