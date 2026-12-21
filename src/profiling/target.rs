use wgpu::{CommandEncoder, QuerySet, RenderPass};
/// A wgpu encoder or pass that accepts timestamp queries.
pub trait Timestamp {
    #[doc(hidden)]
    const IN_PASS: bool;
    #[doc(hidden)]
    fn write(&mut self, queries: &QuerySet, index: u32);
}
impl Timestamp for CommandEncoder {
    const IN_PASS: bool = false;
    #[inline]
    fn write(&mut self, queries: &QuerySet, index: u32) {
        self.write_timestamp(queries, index);
    }
}
impl Timestamp for RenderPass<'_> {
    const IN_PASS: bool = true;
    #[inline]
    fn write(&mut self, queries: &QuerySet, index: u32) {
        self.write_timestamp(queries, index);
    }
}
impl Timestamp for wgpu::ComputePass<'_> {
    const IN_PASS: bool = true;
    #[inline]
    fn write(&mut self, queries: &QuerySet, index: u32) {
        self.write_timestamp(queries, index);
    }
}
