use std::path::Path;

use rmcp::{ErrorData, ServiceExt, model::ErrorCode, transport::stdio};
use tracing::info;

mod tools;

/// Serves the Strata MCP tools and resources over stdio for the given project directory (or `.`).
pub async fn server(project: Option<impl AsRef<Path>>) -> Result<(), ErrorData> {
    let transport = stdio();

    let service = tools::Strata::new(project)
        .await
        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;

    let server = service
        .serve(transport)
        .await
        .map_err(|e| ErrorData::new(ErrorCode(2), e.to_string(), None))?;

    info!("MCP server started");

    server
        .waiting()
        .await
        .map_err(|e| ErrorData::new(ErrorCode(1), e.to_string(), None))?;

    info!("MCP server stopped");
    Ok(())
}
