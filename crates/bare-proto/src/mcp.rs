#[derive(Clone, Copy)]
pub enum Action {
    Reconnect,
    Disable,
    Enable,
}

#[derive(Clone, Copy)]
pub enum AuthAction {
    Login,
    Logout,
    Cancel,
}

#[derive(Clone, Copy)]
pub enum AuthState {
    Unavailable,
    Available,
    Saved,
}

pub struct McpServerView {
    pub disabled: bool,
    pub auth: AuthState,
    pub generation: u64,
}
