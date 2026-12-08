use hameo_llm::ModelCallSpec;
use hameo_llm::ToolSchema;
use hameo_protocol::StepId;
use hameo_protocol::TurnId;
use hameo_tools::ToolError;
use hameo_tools::ToolSchemaPolicy;
use hameo_tools::ToolSpec;
use hameo_tools::prepare_tool_schema;

/// Immutable per-step snapshot freezing model parameters and advertised tools
/// across a model sampling request and its resulting tool batch.
#[derive(Clone, Debug, PartialEq)]
pub struct StepSnapshot {
    pub turn_id: TurnId,
    pub step_id: StepId,
    pub step_index: u32,
    pub call_spec: ModelCallSpec,
    pub tools: Vec<ToolSchema>,
    pub tool_specs: Vec<ToolSpec>,
}

impl StepSnapshot {
    /// Captures a frozen step view from resolved model call settings, registered tools,
    /// and the active [`ToolSchemaPolicy`].
    ///
    /// # Errors
    /// Returns [`ToolError`] if any tool explicitly requires strict schema normalization
    /// and its parameter schema fails strict constraints.
    pub fn capture(
        turn_id: TurnId,
        step_id: StepId,
        step_index: u32,
        call_spec: ModelCallSpec,
        tool_specs: Vec<ToolSpec>,
        schema_policy: &ToolSchemaPolicy,
    ) -> Result<Self, ToolError> {
        let mut tools = Vec::with_capacity(tool_specs.len());
        for spec in &tool_specs {
            tools.push(prepare_tool_schema(spec, schema_policy)?);
        }
        Ok(Self {
            turn_id,
            step_id,
            step_index,
            call_spec,
            tools,
            tool_specs,
        })
    }
}
