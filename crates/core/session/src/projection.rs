use crate::event::SessionEventEnvelope;

/// Deterministic fold over an ordered slice of session events.
pub trait SessionProjection {
    /// Resulting projected state.
    type Output;

    /// Incorporates a single committed session event in sequence order.
    fn apply(&mut self, event: &SessionEventEnvelope);

    /// Finalizes the projection and yields the computed output.
    fn finish(self) -> Self::Output;
}

/// Folds `events` sequentially through `projection` and returns the result.
pub fn project_events<P: SessionProjection>(
    events: &[SessionEventEnvelope],
    mut projection: P,
) -> P::Output {
    for event in events {
        projection.apply(event);
    }
    projection.finish()
}
