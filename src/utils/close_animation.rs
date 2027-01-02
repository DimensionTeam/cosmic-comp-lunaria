// SPDX-License-Identifier: GPL-3.0-only

use std::time::Instant;

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ExportMem, ImportAll, Offscreen, Renderer, damage::OutputDamageTracker,
            element::memory::MemoryRenderBuffer, gles::GlesRenderbuffer,
        },
    },
    utils::{Buffer, Physical, Rectangle, Scale, Size, Transform},
    wayland::seat::WaylandFocus,
};
use tracing::warn;

use crate::{
    backend::render::{RendererRef, element::AsGlowRenderer},
    shell::{
        element::{CosmicMapped, CosmicMappedRenderElement, CosmicSurface},
        layout::floating::ClosingWindow,
    },
    state::{State, advertised_node_for_surface},
    utils::geometry::SizeExt,
};

/// Snapshot the floating window owning `surface` and animate it out.
///
/// Must be called before the surface is unmapped. Takes the shell lock itself.
pub fn start_close_animation<S>(state: &mut State, surface: &S)
where
    CosmicSurface: PartialEq<S>,
{
    let target = {
        let mut shell = state.common.shell.write();
        shell
            .floating_layer_closing_with(surface)
            .and_then(|(layer, mapped)| {
                let geometry = layer.element_geometry(&mapped)?;
                let scale = layer.space.outputs().next()?.current_scale();
                Some((mapped, geometry, scale.fractional_scale()))
            })
    };
    let Some((mapped, geometry, scale)) = target else {
        return;
    };
    let Some(wl_surface) = mapped.active_window().wl_surface().map(|s| s.into_owned()) else {
        return;
    };

    let display_handle = state.common.display_handle.clone();
    let snapshot = state
        .backend
        .offscreen_renderer(|kms| {
            advertised_node_for_surface(&wl_surface, &display_handle)
                .or(*kms.primary_node.read().unwrap())
        })
        .map_err(anyhow::Error::from)
        .and_then(|renderer| {
            let size = geometry.size.as_logical();
            let size: Size<i32, Buffer> = size
                .to_f64()
                .to_physical(scale)
                .to_i32_round::<i32>()
                .to_logical(1)
                .to_buffer(1, Transform::Normal);
            match renderer {
                RendererRef::Glow(renderer) => render_snapshot(renderer, &mapped, size, scale),
                RendererRef::GlMulti(mut renderer) => {
                    render_snapshot(&mut renderer, &mapped, size, scale)
                }
            }
        });

    match snapshot {
        Ok(Some((buffer, buffer_size))) => {
            let mut shell = state.common.shell.write();
            if let Some((layer, _)) = shell.floating_layer_closing_with(surface) {
                layer.add_closing(ClosingWindow {
                    buffer,
                    buffer_size,
                    geometry,
                    start: Instant::now(),
                });
            }
        }
        // the client already removed its contents
        Ok(None) => {}
        Err(err) => warn!(?err, "Failed to snapshot closing window"),
    }
}

fn render_snapshot<R>(
    renderer: &mut R,
    mapped: &CosmicMapped,
    size: Size<i32, Buffer>,
    scale: f64,
) -> anyhow::Result<Option<(MemoryRenderBuffer, Size<i32, Buffer>)>>
where
    R: Renderer + ImportAll + Offscreen<GlesRenderbuffer> + ExportMem + AsGlowRenderer,
    R::TextureId: Send + Clone + 'static,
    R::Error: Send + Sync + 'static,
    CosmicMappedRenderElement<R>: smithay::backend::renderer::element::RenderElement<R>,
{
    let location = smithay::desktop::space::SpaceElement::geometry(mapped)
        .loc
        .to_f64()
        .to_physical(scale)
        .to_i32_round::<i32>();

    let mut elements = Vec::new();
    let mut below = Vec::new();
    mapped.push_render_elements(
        renderer,
        (-location.x, -location.y).into(),
        None,
        Scale::from(scale),
        1.0,
        Some(false),
        None,
        &mut |elem| elements.push(elem),
        &mut |elem| below.push(elem),
    );
    elements.append(&mut below);
    if elements.is_empty() || size.w <= 0 || size.h <= 0 {
        return Ok(None);
    }

    let format = Fourcc::Abgr8888;
    let mut render_buffer = Offscreen::<GlesRenderbuffer>::create_buffer(renderer, format, size)?;
    let mut fb = renderer.bind(&mut render_buffer)?;
    let output_size: Size<i32, Physical> = (size.w, size.h).into();
    OutputDamageTracker::new(output_size, scale, Transform::Normal)
        .render_output(renderer, &mut fb, 0, &elements, [0.0, 0.0, 0.0, 0.0])
        .map_err(|err| match err {
            smithay::backend::renderer::damage::Error::Rendering(err) => err,
            smithay::backend::renderer::damage::Error::OutputNoMode(_) => unreachable!(),
        })?;
    let mapping = renderer.copy_framebuffer(&fb, Rectangle::from_size(size), format)?;
    let data = renderer.map_texture(&mapping)?;
    let buffer = MemoryRenderBuffer::from_slice(data, format, size, 1, Transform::Normal, None);

    Ok(Some((buffer, size)))
}
