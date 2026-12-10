use std::sync::Arc;

use bytes::Bytes;
use praxis_filter::{
    AnyFilter, BodyAccess, BodyMode, FilterAction, FilterError, FilterFactory, FilterRegistry,
    HttpFilter, HttpFilterContext,
};
use rhaf_portal_core::lifecycle::Reservations;
use tokio::sync::Mutex;
use wanaku_types::mcp_methods::TOOLS_LIST;
use wanaku_types::metadata::MCP_METHOD_KEY;

const NAME: &str = "rhaf_tool_list";

pub fn register(
    registry: &mut FilterRegistry,
    reservations: &Arc<Mutex<Reservations>>,
) -> Result<(), FilterError> {
    let AnyFilter::Http(tool_list) =
        registry.create("wanaku_tool_list", &serde_yaml::Value::Null)?
    else {
        return Err("Wanaku tool list must be an HTTP filter".into());
    };
    let tool_list: Arc<dyn HttpFilter> = tool_list.into();
    let reservations = Arc::clone(reservations);
    registry.register(
        NAME,
        FilterFactory::Http(Arc::new(move |_| {
            Ok(Box::new(ToolList {
                tool_list: Arc::clone(&tool_list),
                reservations: Arc::clone(&reservations),
            }))
        })),
    )
}

struct ToolList {
    tool_list: Arc<dyn HttpFilter>,
    reservations: Arc<Mutex<Reservations>>,
}

#[async_trait::async_trait]
impl HttpFilter for ToolList {
    fn name(&self) -> &'static str {
        NAME
    }

    fn request_body_access(&self) -> BodyAccess {
        self.tool_list.request_body_access()
    }

    fn request_body_mode(&self) -> BodyMode {
        self.tool_list.request_body_mode()
    }

    async fn on_request(
        &self,
        ctx: &mut HttpFilterContext<'_>,
    ) -> Result<FilterAction, FilterError> {
        self.tool_list.on_request(ctx).await
    }

    async fn on_request_body(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> Result<FilterAction, FilterError> {
        if !end_of_stream || ctx.get_metadata(MCP_METHOD_KEY) != Some(TOOLS_LIST) {
            return Ok(FilterAction::Continue);
        }
        // The pinned Wanaku host swaps handler tools separately from forward
        // inventory. Take the lifecycle guard while reading the combined list.
        let _publication = self.reservations.lock().await;
        self.tool_list
            .on_request_body(ctx, body, end_of_stream)
            .await
    }
}
