use super::*;
use crate::host::transition;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4};
use windows::core::Interface;

// Exercise the presentation shader itself. A float target keeps quantization
// out of the transfer-function comparison. Never install the WARP pass in
// the process-wide cache used by the real presenter.
#[test]
fn color_filter_sdr_and_hdr10_pixels() -> windows::core::Result<()> {
    // SAFETY: all command resources live through the blocking fence wait.
    unsafe {
        let adapter = CreateDXGIFactory1::<IDXGIFactory4>()?.EnumWarpAdapter::<IDXGIAdapter>()?;
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device)?;
        let device = device.unwrap();
        let pass = Pass::new(&device)?;
        let queue: ID3D12CommandQueue =
            device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default())?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let kind = D3D12_COMMAND_LIST_TYPE_DIRECT;
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(kind)?;
        let rtvs: ID3D12DescriptorHeap =
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                ..Default::default()
            })?;
        let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
        let rt = D3D12_RESOURCE_STATE_RENDER_TARGET;
        let make = |format, width, height| -> windows::core::Result<ID3D12Resource> {
            let mut texture = None;
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: width,
                    Height: height,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: format,
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    ..Default::default()
                },
                rt,
                None,
                &mut texture,
            )?;
            Ok(texture.unwrap())
        };

        let format = DXGI_FORMAT_R32G32B32A32_FLOAT;
        let mut signal = 0;
        let mut pixel =
            |source: [f32; 4], layer: Layer, hdr: bool| -> windows::core::Result<[f32; 4]> {
                allocator.Reset()?;
                let list: ID3D12GraphicsCommandList =
                    device.CreateCommandList(0, kind, &allocator, None)?;
                let panel = make(format, 1, 1)?;
                let back = make(format, 1, 1)?;
                device.CreateRenderTargetView(&panel, None, rtv);
                list.ClearRenderTargetView(rtv, &source, None);
                list.ResourceBarrier(&[transition(
                    &panel,
                    rt,
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                )]);
                device.CreateRenderTargetView(&back, None, rtv);
                list.ClearRenderTargetView(rtv, &[0.0; 4], None);
                let pipeline = pass.pipeline(&device, format, layer.kind()).unwrap();
                draw(
                    &pass,
                    &device,
                    &list,
                    &pipeline,
                    rtv,
                    [1, 1],
                    &panel,
                    format,
                    layer,
                    hdr,
                );
                list.ResourceBarrier(&[transition(&back, rt, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
                let mut bytes = 0;
                device.GetCopyableFootprints(
                    &back.GetDesc(),
                    0,
                    1,
                    0,
                    Some(&mut footprint),
                    None,
                    None,
                    Some(&mut bytes),
                );
                let mut readback: Option<ID3D12Resource> = None;
                device.CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_READBACK,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Flags: D3D12_RESOURCE_FLAG_NONE,
                        ..crate::poolheap::buffer_desc(bytes)
                    },
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut readback,
                )?;
                let readback = readback.unwrap();
                let dst = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&readback),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: footprint,
                    },
                };
                let src = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&back),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        SubresourceIndex: 0,
                    },
                };
                list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
                list.Close()?;
                queue.ExecuteCommandLists(&[Some(list.cast()?)]);
                signal += 1;
                queue.Signal(&fence, signal)?;
                fence.SetEventOnCompletion(signal, Default::default())?;
                assert_eq!(fence.GetCompletedValue(), signal);
                let mut data = std::ptr::null_mut();
                readback.Map(0, None, Some(&mut data))?;
                let result = *data.cast::<[f32; 4]>();
                readback.Unmap(0, Some(&D3D12_RANGE::default()));
                Ok(result)
            };

        // Encode independently of the shader, from linear BT.709 or BT.2020 nits.
        for hdr in [false, true] {
            let encode = |v: f64| -> f32 {
                if hdr {
                    let y = (v / 10000.0).powf(2610.0 / 16384.0);
                    ((3424.0 + 2413.0 * 32.0 * y) / (4096.0 + 2392.0 * 32.0 * y))
                        .powf(2523.0 / 32.0) as f32
                } else if v <= 0.0031308 {
                    (12.92 * v) as f32
                } else {
                    (1.055 * v.powf(1.0 / 2.4) - 0.055) as f32
                }
            };
            let scale = if hdr { 1000.0 } else { 1.0 };
            let source = [
                encode(0.9 * scale),
                encode(0.8 * scale),
                encode(0.4 * scale),
                1.0,
            ];
            let overlay = pixel(source, Layer::Overlay, hdr)?;
            assert_eq!(pixel(source, Layer::Scene, hdr)?, source);
            assert_eq!(pixel(source, Layer::Corrected(0.0), hdr)?, source);
            for grey_or_yellow in [[0.5, 0.5, 0.5, 1.0], [1.0, 1.0, 0.0, 1.0]] {
                assert_eq!(
                    pixel(grey_or_yellow, Layer::Corrected(1.0), hdr)?,
                    grey_or_yellow
                );
            }
            for strength in [0.25, 0.5, 0.75, 1.0] {
                let got = pixel(source, Layer::Corrected(strength), hdr)?;
                let lift = 0.12 * f64::from(strength);
                let loss = lift * if hdr { 0.0593 } else { 0.0722 };
                for (channel, linear) in [0.9 - loss, 0.8 - loss, 0.4 + lift - loss]
                    .into_iter()
                    .enumerate()
                {
                    let expected = encode(linear * scale);
                    assert!(
                        (got[channel] - expected).abs() < 0.0001,
                        "HDR {hdr}, {strength}, {got:?}, channel {channel}: {expected}"
                    );
                }
                assert_eq!(got[3], 1.0);
            }
            assert_eq!(pixel(source, Layer::Overlay, hdr)?, overlay);
        }
    }
    Ok(())
}

#[test]
fn hdr_overlay_flags_avoid_double_gamma_and_pq_reencode() {
    // Issue #5076: _SRGB overlay views set bit 4 so `texel` does not re-apply pow(2.2).
    for srgb in [DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB] {
        assert_eq!(pass_flags(&Layer::Overlay, srgb, true), 2 | 4);
        assert_eq!(pass_flags(&Layer::Overlay, srgb, false), 0);
        assert_eq!(pass_flags(&Layer::Corrected(0.5), srgb, false), 4);
        assert_eq!(pass_flags(&Layer::Corrected(0.5), srgb, true), 1 | 4);
    }
    // Plain UNORM SDR overlay views still run the full sRGB -> linear -> BT.2020 -> PQ path.
    for unorm in [DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM] {
        assert_eq!(pass_flags(&Layer::Overlay, unorm, true), 2);
        assert_eq!(pass_flags(&Layer::Overlay, unorm, false), 0);
    }
    // 10-bit PQ HDR overlay planes bypass SDR-to-PQ completely.
    assert_eq!(pass_flags(&Layer::Overlay, DXGI_FORMAT_R10G10B10A2_UNORM, true), 0);
    assert_eq!(pass_flags(&Layer::Overlay, DXGI_FORMAT_R10G10B10A2_UNORM, false), 0);
    assert_eq!(pass_flags(&Layer::Scene, DXGI_FORMAT_R10G10B10A2_UNORM, true), 1);
}

#[test]
fn hdr_overlay_srgb_and_pq_views_render_without_crushing() -> windows::core::Result<()> {
    // SAFETY: all command resources live through the blocking fence wait.
    unsafe {
        let adapter = CreateDXGIFactory1::<IDXGIFactory4>()?.EnumWarpAdapter::<IDXGIAdapter>()?;
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device)?;
        let device = device.unwrap();
        let pass = Pass::new(&device)?;
        let queue: ID3D12CommandQueue =
            device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default())?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let kind = D3D12_COMMAND_LIST_TYPE_DIRECT;
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(kind)?;
        let rtvs: ID3D12DescriptorHeap =
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                ..Default::default()
            })?;
        let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
        let rt = D3D12_RESOURCE_STATE_RENDER_TARGET;
        let make = |format| -> windows::core::Result<ID3D12Resource> {
            let mut texture = None;
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: 1,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: format,
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    ..Default::default()
                },
                rt,
                None,
                &mut texture,
            )?;
            Ok(texture.unwrap())
        };

        let out_fmt = DXGI_FORMAT_R32G32B32A32_FLOAT;
        let mut signal = 0u64;
        let mut run = |tex_fmt, clear_fmt, view_fmt, clear_color: [f32; 4]| -> windows::core::Result<[f32; 4]> {
            allocator.Reset()?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, kind, &allocator, None)?;
            let panel = make(tex_fmt)?;
            let back = make(out_fmt)?;
            let panel_rtv = D3D12_RENDER_TARGET_VIEW_DESC {
                Format: clear_fmt,
                ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            device.CreateRenderTargetView(&panel, Some(&panel_rtv), rtv);
            list.ClearRenderTargetView(rtv, &clear_color, None);
            list.ResourceBarrier(&[transition(&panel, rt, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)]);
            device.CreateRenderTargetView(&back, None, rtv);
            list.ClearRenderTargetView(rtv, &[0.0; 4], None);
            let pipeline = pass.pipeline(&device, out_fmt, PassKind::Overlay).unwrap();
            draw(&pass, &device, &list, &pipeline, rtv, [1, 1], &panel, view_fmt, Layer::Overlay, true);
            list.ResourceBarrier(&[transition(&back, rt, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            let mut bytes = 0;
            device.GetCopyableFootprints(&back.GetDesc(), 0, 1, 0, Some(&mut footprint), None, None, Some(&mut bytes));
            let mut readback: Option<ID3D12Resource> = None;
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC { Flags: D3D12_RESOURCE_FLAG_NONE, ..crate::poolheap::buffer_desc(bytes) },
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut readback,
            )?;
            let readback = readback.unwrap();
            let dst = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&readback),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
            };
            let src = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&back),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
            list.Close()?;
            queue.ExecuteCommandLists(&[Some(list.cast()?)]);
            signal += 1;
            queue.Signal(&fence, signal)?;
            fence.SetEventOnCompletion(signal, Default::default())?;
            let mut data = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut data))?;
            let result = *data.cast::<[f32; 4]>();
            readback.Unmap(0, Some(&D3D12_RANGE::default()));
            Ok(result)
        };

        // Mid-grey 0.5 encoded in UNORM vs viewed as _SRGB (with linear 0.5^2.2 written via UNORM).
        // With the #5076 fix, both paths encode ~linear 0.218 * paper_white to PQ (not 0.218^2.2).
        let unorm_grey = run(
            DXGI_FORMAT_R8G8B8A8_TYPELESS,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            [0.5, 0.5, 0.5, 1.0],
        )?;
        let srgb_grey = run(
            DXGI_FORMAT_R8G8B8A8_TYPELESS,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
            [0.5, 0.5, 0.5, 1.0],
        )?;
        for ch in 0..3 {
            assert!(
                (srgb_grey[ch] - unorm_grey[ch]).abs() < 0.02,
                "sRGB overlay should match UNORM without double-gamma crushing: srgb={srgb_grey:?} unorm={unorm_grey:?}"
            );
        }

        // 10-bit PQ overlay plane must pass through unchanged (not re-encoded as SDR).
        let pq_in = [0.6, 0.4, 0.2, 1.0];
        let pq_out = run(
            DXGI_FORMAT_R10G10B10A2_UNORM,
            DXGI_FORMAT_R10G10B10A2_UNORM,
            DXGI_FORMAT_R10G10B10A2_UNORM,
            pq_in,
        )?;
        for ch in 0..3 {
            assert!(
                (pq_out[ch] - pq_in[ch]).abs() < 0.005,
                "R10G10B10A2_UNORM HDR overlay should bypass SDR->PQ: got={pq_out:?} expected={pq_in:?}"
            );
        }
    }
    Ok(())
}
