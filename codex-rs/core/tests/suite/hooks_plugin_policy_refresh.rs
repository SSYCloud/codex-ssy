//! Native plugin hook admission must follow policy changes within an active turn.

enum PluginPolicyRefresh {
    System,
    ClearSession,
}
