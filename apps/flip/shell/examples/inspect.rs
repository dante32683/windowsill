//! Load the actual DLL, activate its COM classes, and inspect real Shell selections.
//! cargo run -p flip-shell --example inspect -- <dll> [disposable files...]
#![cfg_attr(not(windows), allow(unused))]

#[cfg(windows)]
fn main() -> windows::core::Result<()> {
    use std::{
        ffi::c_void,
        os::windows::ffi::OsStrExt,
        path::{Path, PathBuf},
        ptr,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };
    use windows::{
        Win32::{
            Foundation::{E_POINTER, S_FALSE, S_OK},
            System::{
                Com::{
                    COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
                    IClassFactory,
                },
                LibraryLoader::{GetProcAddress, LoadLibraryW},
                ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
                Threading::GetCurrentProcess,
            },
            UI::{
                Shell::{
                    Common::ITEMIDLIST, ECF_SEPARATORBEFORE, ECS_ENABLED, ECS_HIDDEN,
                    IExplorerCommand, IShellItemArray, SHCreateShellItemArrayFromIDLists,
                    SHParseDisplayName,
                },
                WindowsAndMessaging::{
                    DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
                },
            },
        },
        core::{GUID, HRESULT, Interface, PCWSTR, s},
    };

    type GetClass =
        unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
    type CanUnload = unsafe extern "system" fn() -> HRESULT;
    #[derive(Clone, Copy)]
    struct Memory {
        working_set: usize,
        private_bytes: usize,
    }
    fn memory() -> windows::core::Result<Memory> {
        let mut counters = PROCESS_MEMORY_COUNTERS_EX {
            cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        unsafe {
            GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&raw mut counters).cast(),
                size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            )?;
        }
        Ok(Memory {
            working_set: counters.WorkingSetSize,
            private_bytes: counters.PrivateUsage,
        })
    }
    fn report_memory(label: &str, current: Memory, baseline: Memory) {
        println!(
            "{label}: working_set_bytes={}, private_bytes={}, working_set_delta_bytes={:+}, private_delta_bytes={:+}",
            current.working_set,
            current.private_bytes,
            current.working_set as i128 - baseline.working_set as i128,
            current.private_bytes as i128 - baseline.private_bytes as i128
        );
    }
    fn report_timings(label: &str, samples: &[Duration]) {
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let percentile =
            |percent: usize| sorted[(sorted.len() * percent).div_ceil(100).saturating_sub(1)];
        println!(
            "{label}: samples={}, first_ms={:.3}, p50_ms={:.3}, p95_ms={:.3}, max_ms={:.3}",
            samples.len(),
            samples[0].as_secs_f64() * 1000.,
            percentile(50).as_secs_f64() * 1000.,
            percentile(95).as_secs_f64() * 1000.,
            sorted.last().unwrap().as_secs_f64() * 1000.
        );
    }
    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }
    unsafe fn selection(paths: &[PathBuf]) -> windows::core::Result<IShellItemArray> {
        let mut pidls = Vec::<*const ITEMIDLIST>::new();
        for path in paths {
            let mut pidl = ptr::null_mut();
            let encoded = wide(path);
            let result =
                unsafe { SHParseDisplayName(PCWSTR(encoded.as_ptr()), None, &mut pidl, 0, None) };
            if let Err(error) = result {
                for p in pidls {
                    unsafe {
                        CoTaskMemFree(Some(p.cast()));
                    }
                }
                return Err(error);
            }
            pidls.push(pidl);
        }
        let result = unsafe { SHCreateShellItemArrayFromIDLists(&pidls) };
        for p in pidls {
            unsafe {
                CoTaskMemFree(Some(p.cast()));
            }
        }
        result
    }
    unsafe fn command(get: GetClass, clsid: &GUID) -> windows::core::Result<IExplorerCommand> {
        let mut raw = ptr::null_mut();
        unsafe {
            get(clsid, &IClassFactory::IID, &mut raw).ok()?;
        }
        let factory = unsafe { IClassFactory::from_raw(raw) };
        unsafe { factory.CreateInstance(None) }
    }
    unsafe fn time_menu(
        command: &IExplorerCommand,
        items: &IShellItemArray,
    ) -> windows::core::Result<(
        Duration,
        Duration,
        windows::Win32::UI::Shell::IEnumExplorerCommand,
    )> {
        let start = Instant::now();
        assert_eq!(
            unsafe { command.GetState(items, false)? },
            ECS_ENABLED.0 as u32
        );
        let state = start.elapsed();
        let start = Instant::now();
        let children = unsafe { command.EnumSubCommands()? };
        Ok((state, start.elapsed(), children))
    }
    unsafe fn inspect(
        command: &IExplorerCommand,
        items: &IShellItemArray,
    ) -> windows::core::Result<(u32, Vec<String>, Duration)> {
        let start = Instant::now();
        let state = unsafe { command.GetState(items, false)? };
        let mut titles = Vec::new();
        if state == ECS_ENABLED.0 as u32
            && let Ok(commands) = unsafe { command.EnumSubCommands() }
        {
            loop {
                let mut next = [None];
                let mut fetched = 0;
                let result = unsafe { commands.Next(&mut next, Some(&mut fetched)) };
                if fetched == 0 {
                    break;
                }
                let next = next[0].take().unwrap();
                // Children preserve their parent's selection even when the
                // Shell asks for state without passing the array again.
                assert_eq!(unsafe { next.GetState(None, false)? }, ECS_ENABLED.0 as u32);
                if unsafe { next.GetFlags()? } & ECF_SEPARATORBEFORE.0 as u32 != 0 {
                    titles.push("---".into());
                }
                let title = unsafe { next.GetTitle(items)? };
                titles.push(unsafe { title.to_string()? });
                unsafe {
                    CoTaskMemFree(Some(title.0.cast()));
                }
                if result == S_FALSE {
                    break;
                }
                result.ok()?;
            }
        }
        Ok((state, titles, start.elapsed()))
    }

    let mut args = std::env::args_os().skip(1);
    let dll = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/debug/flip_shell.dll"));
    let inputs: Vec<_> = args.map(PathBuf::from).collect();
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let temp =
        std::env::temp_dir().join(format!("flip-shell-inspect-{}-{stamp}", std::process::id()));
    std::fs::create_dir(&temp).unwrap();
    let png = temp.join("a sample.png");
    let jpg = temp.join("a sample.jpg");
    let md = temp.join("a sample.md");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\n").unwrap();
    std::fs::write(&jpg, b"\xff\xd8\xff").unwrap();
    std::fs::write(&md, b"# Example\n").unwrap();
    let mut sampled = Vec::new();
    for index in 0..32 {
        let path = temp.join(format!("sample {index}.png"));
        std::fs::write(&path, b"\x89PNG\r\n\x1a\n").unwrap();
        sampled.push(path);
    }
    // Prepare the fixtures and initialize Shell selection handling before the
    // baseline, so their unrelated startup cost is not attributed to the DLL.
    let benchmark_items = unsafe { selection(&sampled)? };
    assert_eq!(unsafe { benchmark_items.GetCount()? }, 32);
    let dll_size = std::fs::metadata(&dll)?.len();
    let encoded = wide(&dll);
    let baseline = memory()?;
    let module = unsafe { LoadLibraryW(PCWSTR(encoded.as_ptr()))? };
    let loaded = memory()?;
    let get: GetClass = unsafe {
        std::mem::transmute(
            GetProcAddress(module, s!("DllGetClassObject")).expect("DllGetClassObject export"),
        )
    };
    let unload: CanUnload = unsafe {
        std::mem::transmute(
            GetProcAddress(module, s!("DllCanUnloadNow")).expect("DllCanUnloadNow export"),
        )
    };
    assert_eq!(
        unsafe { get(ptr::null(), ptr::null(), ptr::null_mut()) },
        E_POINTER
    );
    let first = unsafe { command(get, &flip_shell::CONVERT_CLSID)? };
    let (state_time, enum_time, children) = unsafe { time_menu(&first, &benchmark_items)? };
    // Capture while the command, enumerator, child commands, and any finishing
    // worker are alive, rather than after they have released their allocations.
    let after_first_menu = memory()?;
    drop(children);
    drop(first);
    let mut state_samples = vec![state_time];
    let mut enum_samples = vec![enum_time];
    let mut total_samples = vec![state_time + enum_time];
    // A fresh command each time measures the first probe for each menu opening;
    // reusing one command would mostly measure reads from its completed cache.
    for _ in 1..32 {
        let command = unsafe { command(get, &flip_shell::CONVERT_CLSID)? };
        let (state, enumeration, _) = unsafe { time_menu(&command, &benchmark_items)? };
        state_samples.push(state);
        enum_samples.push(enumeration);
        total_samples.push(state + enumeration);
    }
    let after_samples = memory()?;
    println!("DLL file size: {dll_size} bytes");
    report_memory("Before LoadLibrary", baseline, baseline);
    report_memory("After LoadLibrary", loaded, baseline);
    report_memory(
        "After first menu for 32 files (objects alive)",
        after_first_menu,
        baseline,
    );
    report_timings("32-file GetState", &state_samples);
    report_timings("32-file EnumSubCommands", &enum_samples);
    report_timings("32-file GetState+EnumSubCommands", &total_samples);
    report_memory("After 32 fresh menu samples", after_samples, baseline);
    let cases = if inputs.is_empty() {
        sampled.push(md.clone());
        let mut folder_last = sampled[..32].to_vec();
        folder_last.push(temp.clone());
        vec![
            (
                "mixed image formats",
                vec![png.clone(), jpg],
                Some(vec![
                    "WEBP",
                    "JPG",
                    "PNG",
                    "AVIF",
                    "GIF",
                    "---",
                    "Smaller",
                    "---",
                    "Remove location and camera info",
                ]),
            ),
            ("mixed families", vec![png, md], Some(vec![])),
            ("folder", vec![temp.clone()], Some(vec![])),
            (
                "33 files: only first32 determine targets",
                sampled,
                Some(vec![
                    "WEBP",
                    "JPG",
                    "PNG",
                    "AVIF",
                    "GIF",
                    "---",
                    "Smaller",
                    "---",
                    "Remove location and camera info",
                ]),
            ),
            ("folder after target sample", folder_last, Some(vec![])),
        ]
    } else {
        vec![("supplied files", inputs, None)]
    };
    let mut worst = total_samples.iter().copied().max().unwrap();
    for (name, paths, expected) in cases {
        let items = unsafe { selection(&paths)? };
        assert_eq!(unsafe { items.GetCount()? } as usize, paths.len());
        let convert = unsafe { command(get, &flip_shell::CONVERT_CLSID)? };
        // GetTitle can precede GetState; both must establish the selection.
        let title = unsafe { convert.GetTitle(&items)? };
        unsafe {
            CoTaskMemFree(Some(title.0.cast()));
        }
        let title_only = unsafe { command(get, &flip_shell::CONVERT_CLSID)? };
        let title = unsafe { title_only.GetTitle(&items)? };
        unsafe {
            CoTaskMemFree(Some(title.0.cast()));
        }
        let commands = unsafe { title_only.EnumSubCommands()? };
        assert!(unsafe { commands.Skip(u32::MAX) }.is_ok()); // S_FALSE is a success HRESULT.
        unsafe {
            commands.Reset()?;
        }
        let clone = unsafe { commands.Clone()? };
        let mut first = [None];
        let mut fetched = 0;
        // Enumeration may return S_FALSE for no item. This smoke check only
        // exercises the cloned enumerator; menu inspection below checks results.
        let _ = unsafe { clone.Next(&mut first, Some(&mut fetched)) };
        let (state, titles, elapsed) = unsafe { inspect(&convert, &items)? };
        worst = worst.max(elapsed);
        println!(
            "{name}: state={state}, commands={titles:?}, menu_ms={:.3}",
            elapsed.as_secs_f64() * 1000.
        );
        if let Some(expected) = expected {
            assert_eq!(titles, expected);
            assert_eq!(
                state,
                if expected.is_empty() {
                    ECS_HIDDEN
                } else {
                    ECS_ENABLED
                }
                .0 as u32
            );
        }
        // Undo is an item of this menu (listed when a journal exists), not a registered class.
    }
    // Workers retain the DLL until their last engine read finishes.
    for _ in 0..100 {
        if unsafe { unload() } == S_OK {
            break;
        }
        // Let apartment-bound Shell implementations service the worker's
        // marshaled calls while the harness waits for COM unload readiness.
        unsafe {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(unsafe { unload() }, S_OK);
    report_memory(
        "After workers and menu objects released",
        memory()?,
        baseline,
    );
    drop(benchmark_items);
    std::fs::remove_dir_all(temp).unwrap();
    unsafe {
        CoUninitialize();
    }
    println!(
        "Worst menu query: {:.3} ms (budget 50 ms)",
        worst.as_secs_f64() * 1000.
    );
    assert!(
        worst < Duration::from_millis(50),
        "menu exceeded the 50 ms budget"
    );
    // Do not FreeLibrary: workers can finish dropping immediately after signaling
    // their count. The test process exits here, like Explorer's surrogate lifetime.
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This harness requires Windows.");
}
