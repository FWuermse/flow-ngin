//! Run with `cargo run --example profiling --features profiling`. Press F3
//! to see a steady 2 ms update and overlapping 40 ms / 80 ms background jobs.
use flow_ngin::{
    anti_aliasing::AntiAliasing,
    context::Context,
    flow::{GraphicsFlow, Out, run},
    shadow::ShadowConfig,
};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

struct Simulation;
struct Streaming;

impl GraphicsFlow<(), ()> for Simulation {
    fn on_init(&mut self, ctx: &mut Context, _: &mut ()) -> Out<(), ()> {
        ctx.configure_shadows(ShadowConfig {
            resolution: 512,
            ..Default::default()
        });
        ctx.configure_anti_aliasing(AntiAliasing::TAA(Default::default()));
        ctx.enable_scene_targets(Default::default());
        Out::Empty
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn on_update(&mut self, _: &Context, _: &mut (), _: Duration) -> Out<(), ()> {
        flow_ngin::profiler::measure("Simulation step", || {
            flow_ngin::profiler::measure("Physics", || {
                std::thread::sleep(Duration::from_millis(2))
            });
        });
        Out::Empty
    }
}

impl GraphicsFlow<(), ()> for Streaming {
    #[cfg(not(target_arch = "wasm32"))]
    fn on_tick(&mut self, _: &Context, _: &mut ()) -> Out<(), ()> {
        Out::Composed(
            [40, 80]
                .map(|ms| {
                    Out::FutEvent(vec![Box::new(async move {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                    })])
                })
                .into(),
        )
    }

    fn on_custom_events(&mut self, _: &Context, _: &mut (), _: ()) -> Out<(), ()> {
        Out::Empty
    }
}

fn main() -> anyhow::Result<()> {
    run::<(), ()>(vec![
        Box::new(|_| Box::pin(async { Box::new(Simulation) as _ })),
        Box::new(|_| Box::pin(async { Box::new(Streaming) as _ })),
    ])
}
