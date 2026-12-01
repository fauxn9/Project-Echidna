//! What a small dispatch costs this card, bare and with one thing changed
//! between every two, and the same work as one dispatch whose groups find
//! their dispatch's constants in a table (`docs/learnings/fusion-dispatchs.md`).
//! A measurement, not a check. Ignored by default; run it with
//! `cargo test -p leonida-gpu --release --lib fuse::bench -- --ignored --nocapture`.
//! It needs no title files and runs on the first adapter.

use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::{Interface, PCSTR, s};

/// Bytes of the chain the threads walk (in the card's memory, out of the
/// small caches' reach after a few steps).
const CHAIN: u32 = 64 << 20;
const RUNS: usize = 11;

/// One dispatch as the title's are: 4 root constants (first item, items,
/// steps of the walk, salt), a root UAV, a table with a UAV, a root SRV.
/// Each thread walks `steps` dependent loads and stores one word.
const ONE: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), UAV(u0), DescriptorTable(UAV(u1)), SRV(t0)"
cbuffer C : register(b0) { uint first; uint items; uint steps; uint salt; };
RWByteAddressBuffer outp : register(u0);
RWByteAddressBuffer tabled : register(u1);
ByteAddressBuffer chain : register(t0);
[RootSignature(RS)]
[numthreads(32, 1, 1)]
void main(uint3 g : SV_GroupID, uint3 t : SV_GroupThreadID) {
    uint i = g.x * 32 + t.x;
    if (i >= items) return;
    uint at = ((first + i) * 2654435761u ^ salt) & (CHAIN - 4u);
    for (uint k = 0; k < steps; k++) at = chain.Load(at) & (CHAIN - 4u);
    outp.Store(((first + i) & 0xFFFFFu) * 4, at + 1);
    if (salt == 0xFFFFFFFFu) tabled.Store(0, at);
}
"#;

/// The same work as one dispatch: group `g` reads which dispatch it was
/// part of and its group there (`map`), then that dispatch's constants
/// (`records`).
const FUSED: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), UAV(u0), DescriptorTable(UAV(u1)), SRV(t0), SRV(t1), SRV(t2)"
cbuffer C : register(b0) { uint unused0; uint unused1; uint unused2; uint unused3; };
RWByteAddressBuffer outp : register(u0);
RWByteAddressBuffer tabled : register(u1);
ByteAddressBuffer chain : register(t0);
ByteAddressBuffer map : register(t1);
ByteAddressBuffer records : register(t2);
[RootSignature(RS)]
[numthreads(32, 1, 1)]
void main(uint3 g : SV_GroupID, uint3 t : SV_GroupThreadID) {
    uint2 m = map.Load2(g.x * 8);
    uint4 c = records.Load4(m.x * 16);
    uint first = c.x, items = c.y, steps = c.z, salt = c.w;
    uint i = m.y * 32 + t.x;
    if (i >= items) return;
    uint at = ((first + i) * 2654435761u ^ salt) & (CHAIN - 4u);
    for (uint k = 0; k < steps; k++) at = chain.Load(at) & (CHAIN - 4u);
    outp.Store(((first + i) & 0xFFFFFu) * 4, at + 1);
    if (salt == 0xFFFFFFFFu) tabled.Store(0, at);
}
"#;

struct Pass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

/// Shader model 6.6 with `dxc.exe` of the Windows SDK, as the translated
/// title's programs are (views picked from the heap by index); none
/// without the SDK.
fn dxc(source: &str) -> Option<Vec<u8>> {
    let sdk = std::path::Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let exe = std::fs::read_dir(sdk)
        .ok()?
        .flatten()
        .map(|e| e.path().join(r"x64\dxc.exe"))
        .filter(|p| p.exists())
        .max()?;
    let dir = std::env::temp_dir().join(format!("leonida-fuse-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let (src, out) = (dir.join("cs.hlsl"), dir.join("cs.cso"));
    std::fs::write(&src, format!("#define CHAIN {CHAIN}u\n{source}")).ok()?;
    let ok = std::process::Command::new(exe)
        .args(["-T", "cs_6_6", "-E", "main", "-Fo"])
        .arg(&out)
        .arg(&src)
        .status()
        .ok()?
        .success();
    let bytes = ok.then(|| std::fs::read(&out).ok()).flatten();
    let _ = std::fs::remove_dir_all(&dir);
    bytes
}

fn make_dxil(device: &ID3D12Device, bytes: &[u8]) -> Pass {
    // SAFETY: the bytes hold the root signature and outlive the calls.
    unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes).unwrap();
        let pso = device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
                ..Default::default()
            })
            .unwrap();
        Pass { root, pso }
    }
}

/// The title's zeroing as translated (`compute_graph_ops` ZeroOperation):
/// user data as 8 root constants, a typed UAV picked from the heap.
const ZERO_66: &str = r#"
#define RS "RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED), RootConstants(num32BitConstants=8, b0)"
cbuffer U : register(b0) { uint4 a; uint4 b; };
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 g : SV_GroupID, uint3 t : SV_GroupThreadID) {
    uint i = g.x * 64 + t.x;
    if (i >= b.z) return;
    RWBuffer<uint4> o = ResourceDescriptorHeap[min(b.x >> 5, 63u)];
    o[(b.y * 8 + i * 4) >> 2] = uint4(0, 0, 0, 0);
}
"#;

/// The walk of [`ONE`] in shader model 6.6 with its views from the heap.
const WALK_66: &str = r#"
#define RS "RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED), RootConstants(num32BitConstants=8, b0)"
cbuffer U : register(b0) { uint first; uint items; uint steps; uint salt; uint out_slot; uint chain_slot; uint p0; uint p1; };
[RootSignature(RS)]
[numthreads(32, 1, 1)]
void main(uint3 g : SV_GroupID, uint3 t : SV_GroupThreadID) {
    uint i = g.x * 32 + t.x;
    if (i >= items) return;
    ByteAddressBuffer chain = ResourceDescriptorHeap[chain_slot];
    RWByteAddressBuffer outp = ResourceDescriptorHeap[out_slot];
    uint at = ((first + i) * 2654435761u ^ salt) & (CHAIN - 4u);
    for (uint k = 0; k < steps; k++) at = chain.Load(at) & (CHAIN - 4u);
    outp.Store(((first + i) & 0x3FFu) * 4, at + 1);
}
"#;

#[test]
#[ignore = "benchmark; see the module notes"]
fn bench_heap_dispatches() {
    let (Some(zero), Some(walk)) = (dxc(ZERO_66), dxc(WALK_66)) else {
        eprintln!("no dxc.exe in the Windows SDK");
        return;
    };
    breadcrumbs();
    // SAFETY: as `bench_small_dispatches`.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let adapter: IDXGIAdapter1 = factory.EnumAdapters1(0).unwrap();
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).unwrap();
        let device = device.unwrap();
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
            .unwrap();
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        list.Close().unwrap();
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let event = CreateEventW(None, false, false, None).unwrap();
        let frequency = queue.GetTimestampFrequency().unwrap() as f64;
        let mut submitted = 0u64;
        let mut run = |record: &mut dyn FnMut(&ID3D12GraphicsCommandList)| {
            allocator.Reset().unwrap();
            list.Reset(&allocator, None).unwrap();
            record(&list);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
            submitted += 1;
            queue.Signal(&fence, submitted).unwrap();
            fence.SetEventOnCompletion(submitted, event).unwrap();
            WaitForSingleObject(event, INFINITE);
        };
        let zero = make_dxil(&device, &zero);
        let walk = make_dxil(&device, &walk);
        let outp = buffer(&device, D3D12_HEAP_TYPE_DEFAULT, 8 << 20, true);
        let chain = buffer(&device, D3D12_HEAP_TYPE_DEFAULT, u64::from(CHAIN), false);
        let heap: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 130,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
        let at = |k: u32| {
            let mut h = heap.GetCPUDescriptorHandleForHeapStart();
            h.ptr += (k * step) as usize;
            h
        };
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G32B32A32_UINT};
        for k in 0..64u32 {
            // Typed views (the zeroing) at 0..64, raw ones (the walk) at 64..128.
            device.CreateUnorderedAccessView(
                &outp,
                None,
                Some(&D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R32G32B32A32_UINT,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV { FirstElement: u64::from(k) * 4096, NumElements: 4096, ..Default::default() },
                    },
                }),
                at(k),
            );
            device.CreateUnorderedAccessView(
                &outp,
                None,
                Some(&D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV {
                            FirstElement: u64::from(k) * 1024,
                            NumElements: 1024,
                            Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                            ..Default::default()
                        },
                    },
                }),
                at(64 + k),
            );
        }
        device.CreateShaderResourceView(
            &chain,
            Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: 0,
                        NumElements: CHAIN / 4,
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        ..Default::default()
                    },
                },
            }),
            at(128),
        );
        let stamps: ID3D12QueryHeap = {
            let mut h: Option<ID3D12QueryHeap> = None;
            device
                .CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 },
                    &mut h,
                )
                .unwrap();
            h.unwrap()
        };
        let back = buffer(&device, D3D12_HEAP_TYPE_READBACK, 16, false);
        println!("shader model 6.6, views from the heap (card µs, median of {RUNS}; per dispatch in brackets)");
        for (shape, pass, n, threads, steps) in
            [("zeroing", &zero, 34u32, 64u32, 0u32), ("imposters", &walk, 164, 32, 8), ("skinning", &walk, 305, 32, 16)]
        {
            println!("{shape}: {n} dispatches of one group of {threads}");
            for (case, changes, barrier) in [("Nothing", false, false), ("Constants", true, false), ("Constants+barrier", true, true)] {
                let mut times = Vec::with_capacity(RUNS);
                for _ in 0..RUNS {
                    run(&mut |l| {
                        l.SetDescriptorHeaps(&[Some(heap.clone())]);
                        l.SetComputeRootSignature(&pass.root);
                        l.SetPipelineState(&pass.pso);
                        let words = |d: u32| -> [u32; 8] {
                            if std::ptr::eq(pass, &zero) {
                                [0, 0, 0, 0, (d % 64) << 5, d * 16, threads, 0]
                            } else {
                                [d * threads, threads, steps, d.wrapping_mul(0x85EB_CA6B), 64 + d % 64, 128, 0, 0]
                            }
                        };
                        let w = words(0);
                        l.SetComputeRoot32BitConstants(0, 8, w.as_ptr().cast(), 0);
                        l.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                        for d in 0..n {
                            if changes {
                                let w = words(d);
                                l.SetComputeRoot32BitConstants(0, 8, w.as_ptr().cast(), 0);
                            }
                            l.Dispatch(1, 1, 1);
                            if barrier {
                                l.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                        UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                                            pResource: std::mem::ManuallyDrop::new(None),
                                        }),
                                    },
                                }]);
                            }
                        }
                        l.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                        l.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
                    });
                    let mut data = std::ptr::null_mut();
                    back.Map(0, None, Some(&mut data)).unwrap();
                    let t = std::slice::from_raw_parts(data.cast::<u64>(), 2);
                    times.push(t[1].saturating_sub(t[0]) as f64 / frequency * 1e6);
                    back.Unmap(0, None);
                }
                times.sort_by(f64::total_cmp);
                let us = times[RUNS / 2];
                println!("  {case:<18} {us:>9.1} µs  [{:>6.2} µs]", us / f64::from(n));
            }
        }
        assert!(submitted > 0);
    }
}

fn make(device: &ID3D12Device, source: &str) -> Pass {
    let source = format!("#define CHAIN {CHAIN}u\n{source}");
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source and names outlive the call; out pointers ours.
    unsafe {
        let r = D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            s!("fuse-bench"),
            None,
            None,
            s!("main"),
            PCSTR(c"cs_5_1".as_ptr().cast()),
            0,
            0,
            &mut code,
            Some(&mut errors),
        );
        if r.is_err() {
            let e = errors.unwrap();
            panic!(
                "{}",
                String::from_utf8_lossy(std::slice::from_raw_parts(
                    e.GetBufferPointer().cast::<u8>(),
                    e.GetBufferSize()
                ))
            );
        }
        let code = code.unwrap();
        let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
        let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes).unwrap();
        let pso = device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
                ..Default::default()
            })
            .unwrap();
        Pass { root, pso }
    }
}

fn buffer(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, size: u64, uav: bool) -> ID3D12Resource {
    let mut r: Option<ID3D12Resource> = None;
    // SAFETY: a plain buffer description.
    unsafe {
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: size,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    Flags: if uav { D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS } else { D3D12_RESOURCE_FLAG_NONE },
                    ..Default::default()
                },
                if kind == D3D12_HEAP_TYPE_UPLOAD {
                    D3D12_RESOURCE_STATE_GENERIC_READ
                } else if kind == D3D12_HEAP_TYPE_READBACK {
                    D3D12_RESOURCE_STATE_COPY_DEST
                } else {
                    D3D12_RESOURCE_STATE_COMMON
                },
                None,
                &mut r,
            )
            .unwrap();
    }
    r.unwrap()
}

/// What changes between two dispatches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Between {
    /// Nothing: the same constants and views.
    Nothing,
    /// The root constants.
    Constants,
    /// The root UAV (another address in the same buffer).
    RootUav,
    /// The descriptor table (another slot).
    Table,
    /// Constants, root UAV and table, as the translated title's.
    All,
    /// All, and the pipeline set again (the same one).
    AllAndPipeline,
    /// All, and a barrier for unordered access.
    AllAndBarrier,
    /// One dispatch of all the groups, with the table of constants.
    Fused,
}

/// `FUSE_BENCH_DRED=1`: the device made with the runtime's automatic
/// breadcrumbs, as a diagnostics build with `LEONIDA_D3D12_DRED=light` has
/// them; `=faults`: the faulting address only, as with
/// `LEONIDA_D3D12_DRED=faults` (both are for the whole process: one setting
/// per test run).
fn breadcrumbs() {
    let asked = std::env::var("FUSE_BENCH_DRED").unwrap_or_default();
    if asked == "1" || asked == "faults" {
        let mut dred: Option<ID3D12DeviceRemovedExtendedDataSettings> = None;
        // SAFETY: a plain debug interface query, before any device is made.
        unsafe {
            if D3D12GetDebugInterface(&mut dred).is_ok()
                && let Some(dred) = dred
            {
                if asked == "1" {
                    dred.SetAutoBreadcrumbsEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                }
                dred.SetPageFaultEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                println!("device-removed data on: breadcrumbs {}", asked == "1");
            }
        }
    }
}

#[test]
#[ignore = "benchmark; see the module notes"]
fn bench_small_dispatches() {
    breadcrumbs();
    // SAFETY: plain D3D12 object creation and recording with valid
    // descriptions; every object outlives the lists that use it.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let adapter: IDXGIAdapter1 = factory.EnumAdapters1(0).unwrap();
        let name = String::from_utf16_lossy(&adapter.GetDesc1().unwrap().Description)
            .trim_end_matches('\0')
            .to_owned();
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).unwrap();
        let device = device.unwrap();
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
            .unwrap();
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        list.Close().unwrap();
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let event = CreateEventW(None, false, false, None).unwrap();
        let frequency = queue.GetTimestampFrequency().unwrap() as f64;
        let mut submitted = 0u64;
        let mut run = |record: &mut dyn FnMut(&ID3D12GraphicsCommandList)| {
            allocator.Reset().unwrap();
            list.Reset(&allocator, None).unwrap();
            record(&list);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
            submitted += 1;
            queue.Signal(&fence, submitted).unwrap();
            fence.SetEventOnCompletion(submitted, event).unwrap();
            WaitForSingleObject(event, INFINITE);
        };

        let one = make(&device, ONE);
        let fused = make(&device, FUSED);
        // The chain: each word the byte offset of another, far away.
        let chain = buffer(&device, D3D12_HEAP_TYPE_DEFAULT, u64::from(CHAIN), false);
        let up = buffer(&device, D3D12_HEAP_TYPE_UPLOAD, u64::from(CHAIN), false);
        let mut p = std::ptr::null_mut();
        up.Map(0, None, Some(&mut p)).unwrap();
        let words = std::slice::from_raw_parts_mut(p.cast::<u32>(), (CHAIN / 4) as usize);
        let mut x = 0x9E37_79B9u32;
        for w in words.iter_mut() {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *w = x & (CHAIN - 4);
        }
        up.Unmap(0, None);
        let outp = buffer(&device, D3D12_HEAP_TYPE_DEFAULT, 8 << 20, true);
        // Tables of the fused dispatch (rewritten per case from the CPU:
        // upload memory, as small as the title's per-frame tables).
        let map = buffer(&device, D3D12_HEAP_TYPE_UPLOAD, 1 << 20, false);
        let records = buffer(&device, D3D12_HEAP_TYPE_UPLOAD, 1 << 20, false);
        let (mut map_p, mut rec_p) = (std::ptr::null_mut(), std::ptr::null_mut());
        map.Map(0, None, Some(&mut map_p)).unwrap();
        records.Map(0, None, Some(&mut rec_p)).unwrap();
        let heap: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 64,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
        for k in 0..64u32 {
            let mut h = heap.GetCPUDescriptorHandleForHeapStart();
            h.ptr += (k * step) as usize;
            device.CreateUnorderedAccessView(
                &outp,
                None,
                Some(&D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV {
                            FirstElement: u64::from(k) * 1024,
                            NumElements: 1024,
                            Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                            ..Default::default()
                        },
                    },
                }),
                h,
            );
        }
        let gpu_table = |k: u32| {
            let mut h = heap.GetGPUDescriptorHandleForHeapStart();
            h.ptr += u64::from(k % 64 * step);
            h
        };
        run(&mut |l| {
            l.CopyResource(&chain, &up);
            l.ResourceBarrier(&[crate::host::transition(
                &chain,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            )]);
        });
        let stamps: ID3D12QueryHeap = {
            let mut h: Option<ID3D12QueryHeap> = None;
            device
                .CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 },
                    &mut h,
                )
                .unwrap();
            h.unwrap()
        };
        let back = buffer(&device, D3D12_HEAP_TYPE_READBACK, 16, false);
        let outp_gpu = outp.GetGPUVirtualAddress();
        let chain_gpu = chain.GetGPUVirtualAddress();

        println!("adapter: {name}");
        println!("(card µs for the whole series, median of {RUNS}; per dispatch in brackets)");
        // (dispatches, groups each, steps of the walk): as the imposters
        // (164 x 1 group), the zeroing (34 x 1, no walk), the skinning (305 x 4).
        for (shape, n, groups, steps) in
            [("imposters", 164u32, 1u32, 8u32), ("zeroing", 34, 1, 0), ("skinning", 305, 4, 16), ("skinning, 1 group", 305, 1, 16)]
        {
            // The fused tables.
            for d in 0..n {
                let c = [d * groups * 32, groups * 32, steps, d.wrapping_mul(0x85EB_CA6B)];
                std::ptr::copy_nonoverlapping(c.as_ptr(), rec_p.cast::<u32>().add(d as usize * 4), 4);
                for g in 0..groups {
                    let m = [d, g];
                    std::ptr::copy_nonoverlapping(m.as_ptr(), map_p.cast::<u32>().add(((d * groups + g) * 2) as usize), 2);
                }
            }
            println!("{shape}: {n} dispatches of {groups} group(s) of 32, {steps} dependent loads");
            for between in [
                Between::Nothing,
                Between::Constants,
                Between::RootUav,
                Between::Table,
                Between::All,
                Between::AllAndPipeline,
                Between::AllAndBarrier,
                Between::Fused,
            ] {
                let mut times = Vec::with_capacity(RUNS);
                for _ in 0..RUNS {
                    run(&mut |l| {
                        l.SetDescriptorHeaps(&[Some(heap.clone())]);
                        let pass = if between == Between::Fused { &fused } else { &one };
                        l.SetComputeRootSignature(&pass.root);
                        l.SetPipelineState(&pass.pso);
                        l.SetComputeRootUnorderedAccessView(1, outp_gpu);
                        l.SetComputeRootDescriptorTable(2, gpu_table(0));
                        l.SetComputeRootShaderResourceView(3, chain_gpu);
                        let c0 = [0u32, groups * 32, steps, 1];
                        l.SetComputeRoot32BitConstants(0, 4, c0.as_ptr().cast(), 0);
                        if between == Between::Fused {
                            l.SetComputeRootShaderResourceView(4, map.GetGPUVirtualAddress());
                            l.SetComputeRootShaderResourceView(5, records.GetGPUVirtualAddress());
                        }
                        l.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                        if between == Between::Fused {
                            l.Dispatch(n * groups, 1, 1);
                        } else {
                            for d in 0..n {
                                let changes_constants = !matches!(between, Between::Nothing | Between::RootUav | Between::Table);
                                if changes_constants {
                                    let c = [d * groups * 32, groups * 32, steps, d.wrapping_mul(0x85EB_CA6B)];
                                    l.SetComputeRoot32BitConstants(0, 4, c.as_ptr().cast(), 0);
                                }
                                if matches!(between, Between::RootUav | Between::All | Between::AllAndPipeline | Between::AllAndBarrier) {
                                    l.SetComputeRootUnorderedAccessView(1, outp_gpu + u64::from(d % 2) * (4 << 20));
                                }
                                if matches!(between, Between::Table | Between::All | Between::AllAndPipeline | Between::AllAndBarrier) {
                                    l.SetComputeRootDescriptorTable(2, gpu_table(d));
                                }
                                if between == Between::AllAndPipeline {
                                    l.SetPipelineState(&pass.pso);
                                }
                                l.Dispatch(groups, 1, 1);
                                if between == Between::AllAndBarrier {
                                    l.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                                        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                                        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                                        Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                                                pResource: std::mem::ManuallyDrop::new(None),
                                            }),
                                        },
                                    }]);
                                }
                            }
                        }
                        l.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                        l.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
                    });
                    let mut data = std::ptr::null_mut();
                    back.Map(0, None, Some(&mut data)).unwrap();
                    let t = std::slice::from_raw_parts(data.cast::<u64>(), 2);
                    times.push(t[1].saturating_sub(t[0]) as f64 / frequency * 1e6);
                    back.Unmap(0, None);
                }
                times.sort_by(f64::total_cmp);
                let us = times[RUNS / 2];
                println!("  {:<16} {:>9.1} µs  [{:>6.2} µs]", format!("{between:?}"), us, us / f64::from(n));
            }
        }
        assert!(submitted > 0);
    }
}

/// Kachow (01/12, `docs/learnings/couts-carte.md`): whether this card runs indirect dispatches
/// back to back as it does direct ones. In nsight-3 the title's 3,300 `ExecuteIndirect` a frame
/// took ~3 µs each where a small direct dispatch takes 0.2, and the four long scattering passes
/// (`CS_Gather_Classified_*`, 1-4 ms each, a few warps a unit) ran one after the other with no
/// barrier between them. Series of small dispatches (as `bench_small_dispatches`), then four long
/// ones (a few groups walking a long chain: latency, not work) alone and in a row, direct and
/// indirect (one record each, as `draw.rs` executes the title's, with and without a count).
#[test]
#[ignore = "benchmark; see the module notes"]
fn bench_indirect_dispatches() {
    breadcrumbs();
    // SAFETY: plain D3D12 object creation and recording with valid descriptions; every object
    // outlives the lists that use it.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let adapter: IDXGIAdapter1 = factory.EnumAdapters1(0).unwrap();
        let name = String::from_utf16_lossy(&adapter.GetDesc1().unwrap().Description).trim_end_matches('\0').to_owned();
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).unwrap();
        let device = device.unwrap();
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
            .unwrap();
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        list.Close().unwrap();
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let event = CreateEventW(None, false, false, None).unwrap();
        let frequency = queue.GetTimestampFrequency().unwrap() as f64;
        let mut submitted = 0u64;
        let mut run = |record: &mut dyn FnMut(&ID3D12GraphicsCommandList)| {
            allocator.Reset().unwrap();
            list.Reset(&allocator, None).unwrap();
            record(&list);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
            submitted += 1;
            queue.Signal(&fence, submitted).unwrap();
            fence.SetEventOnCompletion(submitted, event).unwrap();
            WaitForSingleObject(event, INFINITE);
        };
        let one = make(&device, ONE);
        let chain = buffer(&device, D3D12_HEAP_TYPE_DEFAULT, u64::from(CHAIN), false);
        let up = buffer(&device, D3D12_HEAP_TYPE_UPLOAD, u64::from(CHAIN), false);
        let mut p = std::ptr::null_mut();
        up.Map(0, None, Some(&mut p)).unwrap();
        let words = std::slice::from_raw_parts_mut(p.cast::<u32>(), (CHAIN / 4) as usize);
        let mut x = 0x9E37_79B9u32;
        for w in words.iter_mut() {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *w = x & (CHAIN - 4);
        }
        up.Unmap(0, None);
        let outp = buffer(&device, D3D12_HEAP_TYPE_DEFAULT, 8 << 20, true);
        // The records: 3 words each, 32 bytes apart (as the title keeps them), and a count of 1.
        const MOST: u32 = 512;
        let args_up = buffer(&device, D3D12_HEAP_TYPE_UPLOAD, u64::from(MOST) * 32 + 256, false);
        let args = buffer(&device, D3D12_HEAP_TYPE_DEFAULT, u64::from(MOST) * 32 + 256, false);
        let heap: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        device.CreateUnorderedAccessView(
            &outp,
            None,
            Some(&D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV { FirstElement: 0, NumElements: 1024, Flags: D3D12_BUFFER_UAV_FLAG_RAW, ..Default::default() },
                },
            }),
            heap.GetCPUDescriptorHandleForHeapStart(),
        );
        let arg = [D3D12_INDIRECT_ARGUMENT_DESC { Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, ..Default::default() }];
        let mut signature: Option<ID3D12CommandSignature> = None;
        device
            .CreateCommandSignature(
                &D3D12_COMMAND_SIGNATURE_DESC { ByteStride: 32, NumArgumentDescs: 1, pArgumentDescs: arg.as_ptr(), NodeMask: 0 },
                None::<&ID3D12RootSignature>,
                &mut signature,
            )
            .unwrap();
        let signature = signature.unwrap();
        let stamps: ID3D12QueryHeap = {
            let mut h: Option<ID3D12QueryHeap> = None;
            device
                .CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 }, &mut h)
                .unwrap();
            h.unwrap()
        };
        let back = buffer(&device, D3D12_HEAP_TYPE_READBACK, 16, false);
        let (outp_gpu, chain_gpu) = (outp.GetGPUVirtualAddress(), chain.GetGPUVirtualAddress());
        run(&mut |l| {
            l.CopyResource(&chain, &up);
            l.ResourceBarrier(&[crate::host::transition(
                &chain,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            )]);
        });
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum How {
            Direct,
            Indirect,
            IndirectCounted,
        }
        // Fills the records with `groups` groups each, the count with 1.
        let mut fill = |run: &mut dyn FnMut(&mut dyn FnMut(&ID3D12GraphicsCommandList)), groups: u32| {
            let mut q = std::ptr::null_mut();
            args_up.Map(0, None, Some(&mut q)).unwrap();
            let w = q.cast::<u32>();
            for k in 0..MOST {
                std::ptr::copy_nonoverlapping([groups, 1, 1].as_ptr(), w.add(k as usize * 8), 3);
            }
            *w.add(MOST as usize * 8) = 1;
            args_up.Unmap(0, None);
            run(&mut |l| {
                l.ResourceBarrier(&[crate::host::transition(&args, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
                l.CopyResource(&args, &args_up);
                l.ResourceBarrier(&[crate::host::transition(&args, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)]);
            });
        };
        let mut series = |run: &mut dyn FnMut(&mut dyn FnMut(&ID3D12GraphicsCommandList)), n: u32, groups: u32, steps: u32, how: How| -> f64 {
            let mut times = Vec::with_capacity(RUNS);
            for _ in 0..RUNS {
                run(&mut |l| {
                    if how != How::Direct {
                        l.ResourceBarrier(&[crate::host::transition(&args, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT)]);
                    }
                    l.SetDescriptorHeaps(&[Some(heap.clone())]);
                    l.SetComputeRootSignature(&one.root);
                    l.SetPipelineState(&one.pso);
                    l.SetComputeRootUnorderedAccessView(1, outp_gpu);
                    l.SetComputeRootDescriptorTable(2, heap.GetGPUDescriptorHandleForHeapStart());
                    l.SetComputeRootShaderResourceView(3, chain_gpu);
                    l.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                    for d in 0..n {
                        let c = [d * groups * 32, groups * 32, steps, d.wrapping_mul(0x85EB_CA6B)];
                        l.SetComputeRoot32BitConstants(0, 4, c.as_ptr().cast(), 0);
                        match how {
                            How::Direct => l.Dispatch(groups, 1, 1),
                            How::Indirect => l.ExecuteIndirect(&signature, 1, &args, u64::from(d % MOST) * 32, None, 0),
                            How::IndirectCounted => {
                                l.ExecuteIndirect(&signature, 1, &args, u64::from(d % MOST) * 32, &args, u64::from(MOST) * 32)
                            }
                        }
                    }
                    l.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                    l.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
                    if how != How::Direct {
                        l.ResourceBarrier(&[crate::host::transition(&args, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_COMMON)]);
                    }
                });
                let mut data = std::ptr::null_mut();
                back.Map(0, None, Some(&mut data)).unwrap();
                let t = std::slice::from_raw_parts(data.cast::<u64>(), 2);
                times.push(t[1].saturating_sub(t[0]) as f64 / frequency * 1e6);
                back.Unmap(0, None);
            }
            times.sort_by(f64::total_cmp);
            times[RUNS / 2]
        };
        println!("adapter: {name}");
        println!("(card µs, median of {RUNS}; per dispatch in brackets)");
        for (shape, n, groups, steps) in [("small, as the imposters", 200u32, 1u32, 8u32), ("small, no walk", 200, 1, 0)] {
            fill(&mut run, groups);
            println!("{shape}: {n} dispatches of {groups} group(s), {steps} dependent loads");
            for how in [How::Direct, How::Indirect, How::IndirectCounted] {
                let us = series(&mut run, n, groups, steps, how);
                println!("  {:<16} {:>9.1} µs  [{:>6.2} µs]", format!("{how:?}"), us, us / f64::from(n));
            }
        }
        // Long and thin, as the scattering's gathers: 8 groups walking 3,000 dependent loads.
        let (groups, steps) = (8u32, 3000u32);
        fill(&mut run, groups);
        println!("long: {groups} groups of 32 walking {steps} dependent loads, alone and four in a row");
        for how in [How::Direct, How::Indirect, How::IndirectCounted] {
            let alone = series(&mut run, 1, groups, steps, how);
            let four = series(&mut run, 4, groups, steps, how);
            println!("  {:<16} alone {:>8.1} µs, four {:>8.1} µs ({:.2} x alone)", format!("{how:?}"), alone, four, four / alone);
        }
        assert!(submitted > 0);
    }
}
