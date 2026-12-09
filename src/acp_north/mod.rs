pub mod commands;
pub mod echo;

pub async fn run_stdio() -> agent_client_protocol::Result<()> {
    Err(agent_client_protocol::Error::internal_error().data("pendiente"))
}
