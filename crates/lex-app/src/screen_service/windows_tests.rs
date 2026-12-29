//! Explicit Windows fixture checks. Only the helper window may be captured.
use super::*;
use crate::performance::Profile;
use lex_llm::Backend;
use std::{
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::CloseHandle,
    System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
    UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId},
};

struct Fixture(Child);
impl Fixture {
    async fn open() -> Self {
        Self::open_impl(false, true).await
    }
    async fn open_for_accessibility(controls: bool) -> Self {
        Self::open_impl(controls, false).await
    }
    async fn open_for_buttons() -> Self {
        Self::open_fixture("drawn-buttons", false).await
    }
    async fn open_impl(controls: bool, compose_desktop: bool) -> Self {
        Self::open_fixture(if controls { "1" } else { "0" }, compose_desktop).await
    }
    async fn open_fixture(fixture_kind: &str, compose_desktop: bool) -> Self {
        let script = r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$form=New-Object System.Windows.Forms.Form
$form.Text='LEX Screen Service QA'
$form.Width=800; $form.Height=500; $form.StartPosition='CenterScreen'
$form.BackColor=[Drawing.Color]::White; $form.TopMost=$true
$label=New-Object System.Windows.Forms.Label
$label.Text='LOCAL OCR 2026'; $label.Left=40; $label.Top=40; $label.Width=700; $label.Height=70
$label.Font=New-Object Drawing.Font('Segoe UI',32)
$form.Controls.Add($label)
if($env:LEX_WINDOW_CONTROLS_FIXTURE -eq 'drawn-buttons') {
  $form.Controls.Clear()
  $form.Add_Paint({
    param($sender, $event)
    $g=$event.Graphics
    $font=$sender.Font
    $paintFont=New-Object Drawing.Font('Segoe UI',22)
    try {
      $right=$sender.ClientSize.Width-225
      $bottom=$sender.ClientSize.Height-95
      $g.FillRectangle([Drawing.Brushes]::LightGray,$right,$bottom,174,58)
      $g.DrawString('Сохранить',$paintFont,[Drawing.Brushes]::Black,$right+18,$bottom+9)
      $g.DrawString('Сохранить',$paintFont,[Drawing.Brushes]::Black,45,45)
      $g.FillRectangle([Drawing.Brushes]::LightGray,55,175,150,56)
      $g.DrawString('Выбрать',$paintFont,[Drawing.Brushes]::Black,65,182)
      $g.FillRectangle([Drawing.Brushes]::LightGray,$right+5,$bottom-81,150,56)
      $g.DrawString('Выбрать',$paintFont,[Drawing.Brushes]::Black,$right+15,$bottom-74)
    } finally {
      $paintFont.Dispose()
    }
  })
}
if($env:LEX_WINDOW_CONTROLS_FIXTURE -like 'drawn-icons*') {
  $form.Controls.Clear()
  $form.Add_Paint({
    param($sender, $event)
    $g=$event.Graphics
    $scale=[LexFixtureFocus]::GetDpiForWindow($sender.Handle)/96.0
    $g.ScaleTransform($scale,$scale)
    $g.SmoothingMode=[Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $pen=New-Object Drawing.Pen([Drawing.Color]::Black,3.5)
    $pen.StartCap='Round'; $pen.EndCap='Round'; $pen.LineJoin='Round'
    try {
      function Draw-Search([float]$x,[float]$y,[bool]$zoom,[bool]$button) {
        if($button){$g.FillRectangle([Drawing.Brushes]::LightGray,$x-12,$y-12,50,50)}
        $g.DrawEllipse($pen,$x,$y,16,16)
        $g.DrawLine($pen,$x+14,$y+14,$x+24,$y+24)
        if($zoom){$g.DrawLine($pen,$x+5,$y+8,$x+11,$y+8);$g.DrawLine($pen,$x+8,$y+5,$x+8,$y+11)}
      }
      $x=[int]($sender.ClientSize.Width/$scale)-75
      $bottom=[int]($sender.ClientSize.Height/$scale)-75
      if($env:LEX_WINDOW_CONTROLS_FIXTURE -eq 'drawn-icons-flat') {
        Draw-Search 17 108 $false $false
        $g.DrawRectangle($pen,17,60,24,24)
        $g.DrawRectangle($pen,17,156,24,24)
      } else {
        Draw-Search $x 42 $false $true
      }
      Draw-Search 65 45 $true $true
      Draw-Search 90 147 $false $false
      if($env:LEX_WINDOW_CONTROLS_FIXTURE -eq 'drawn-icons-duplicate'){
        Draw-Search 80 $bottom $false $true
      }
      $g.FillRectangle([Drawing.Brushes]::LightGray,$x-12,$bottom-12,50,50)
      $outline=[Drawing.PointF[]]@(
        [Drawing.PointF]::new($x,$bottom),[Drawing.PointF]::new($x+24,$bottom),
        [Drawing.PointF]::new($x+15,$bottom+11),[Drawing.PointF]::new($x+15,$bottom+24),
        [Drawing.PointF]::new($x+9,$bottom+20),[Drawing.PointF]::new($x+9,$bottom+11)
      )
      $g.DrawPolygon($pen,$outline)
    } finally { $pen.Dispose() }
  })
}
$panel=New-Object System.Windows.Forms.Panel
$panel.Left=170; $panel.Top=170; $panel.Width=400; $panel.Height=200
$panel.BackColor=[Drawing.Color]::Red
if($env:LEX_WINDOW_CONTROLS_FIXTURE -notlike 'drawn-*') { $form.Controls.Add($panel) }
if($env:LEX_WINDOW_CONTROLS_FIXTURE -eq '1') {
  foreach($i in 0..2) {
    $button=New-Object System.Windows.Forms.Button
    $button.Text=@('LEX UIA ACTION','LEX HIDDEN ACTION','LEX DISABLED ACTION')[$i]
    $button.Left=40+220*$i; $button.Top=110; $button.Width=210
    $button.Visible=($i -ne 1); $button.Enabled=($i -ne 2)
    $form.Controls.Add($button)
  }
}
if($env:LEX_WINDOW_CONTROLS_FIXTURE -in 'numbered-focus','numbered-invoke') {
  $script:clicks=@(0,0)
  $form.Controls.Clear()
  foreach($i in 0..1) {
    $button=New-Object System.Windows.Forms.Button
    $button.Text=@('LEX FIRST','LEX SECOND')[$i]
    $button.Left=40; $button.Top=80+60*$i; $button.Width=230
    $button.TabIndex=$i
    $button.Tag=$i
    $button.Add_Click({
      param($sender,$event)
      if ($env:LEX_WINDOW_CONTROLS_FIXTURE -eq 'numbered-focus') { $form.Text='LEX UNEXPECTED CLICK'; return }
      $script:clicks[[int]$sender.Tag]++
      $form.Text='LEX Screen Service QA | Clicks: '+($script:clicks -join '/')
    })
    $form.Controls.Add($button)
  }
  $form.ActiveControl=$form.Controls[0]
}$form.Add_Shown({$form.Activate()})
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class LexFixtureFocus {
    [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, IntPtr process);
    [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
    [DllImport("user32.dll")] static extern bool AttachThreadInput(uint caller, uint target, bool attach);
    [DllImport("user32.dll")] static extern bool ShowWindow(IntPtr hwnd, int command);
    [DllImport("user32.dll")] static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    public static void Show(IntPtr hwnd) {
        ShowWindow(hwnd, 5);
        uint current = GetCurrentThreadId();
        uint foreground = GetWindowThreadProcessId(GetForegroundWindow(), IntPtr.Zero);
        bool attached = foreground != 0 && foreground != current && AttachThreadInput(current, foreground, true);
        try { SetForegroundWindow(hwnd); }
        finally { if (attached) AttachThreadInput(current, foreground, false); }
    }
}
"@
if($env:LEX_WINDOW_CONTROLS_FIXTURE -like 'drawn-*') { [void][LexFixtureFocus]::SetThreadDpiAwarenessContext([IntPtr](-4)) }
$form.Show()
[LexFixtureFocus]::Show($form.Handle)
$form.Activate()
[System.Windows.Forms.Application]::Run()
"#;
        let child = Command::new(
            PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                .join("System32/WindowsPowerShell/v1.0/powershell.exe"),
        )
        .args(["-STA", "-NoProfile", "-Command", script])
        .env("LEX_WINDOW_CONTROLS_FIXTURE", fixture_kind)
        .creation_flags(0x08000000)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
        let mut fixture = Self(child);
        let start = Instant::now();
        let mut composed_frames = 0;
        loop {
            if fixture.target().is_none() {
                if let Some(window) =
                    lex_windows::windows()
                        .unwrap_or_default()
                        .into_iter()
                        .find(|window| {
                            window.pid == fixture.0.id() && window.title == "LEX Screen Service QA"
                        })
                {
                    let _ = unsafe {
                        windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(
                            windows::Win32::Foundation::HWND(window.hwnd as isize),
                        )
                    };
                }
            }
            if fixture.0.try_wait().unwrap().is_some() {
                panic!("QA helper exited before receiving focus");
            }
            // Foreground ownership can precede the compositor's first visible frame.
            // Never feed the previous desktop frame into OCR: wait for our red panel.
            if !compose_desktop && fixture.target().is_some() {
                return fixture;
            }
            if let Some(frame) = fixture.target().and_then(|target| target.capture().ok()) {
                let offset = ((frame.height / 2 * frame.width + frame.width / 2) * 3) as usize;
                let pixel = &frame.rgb[offset..offset + 3];
                if pixel[0] > 200 && pixel[1] < 40 && pixel[2] < 40 {
                    composed_frames += 1;
                    if composed_frames >= 2 {
                        return fixture;
                    }
                } else {
                    composed_frames = 0;
                }
            } else {
                composed_frames = 0;
            }
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "QA helper did not receive focus; no screen capture attempted"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn caption(&self) -> String {
        lex_windows::windows()
            .unwrap()
            .into_iter()
            .find(|window| window.pid == self.0.id())
            .expect("fixture window")
            .title
    }

    fn target(&self) -> Option<perception::Target> {
        unsafe {
            let window = GetForegroundWindow();
            let mut pid = 0;
            GetWindowThreadProcessId(window, Some(&mut pid));
            let mut title = [0u16; 100];
            let count = GetWindowTextW(window, &mut title);
            if pid != self.0.id()
                || String::from_utf16_lossy(&title[..count as usize]) != "LEX Screen Service QA"
            {
                return None;
            }
        }
        perception::Target::foreground()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn resources(backend: Backend) -> perception::Resources {
    let assets = PathBuf::from(
        std::env::var_os("LEX_MODEL_TEST_ASSETS").expect("Supply isolated test assets"),
    );
    perception::Resources {
        runtime: assets.join("runtime"),
        assets,
        backend: Some(backend),
    }
}

async fn loaded(resources: &perception::Resources, profile: Profile) -> local_models::Service {
    let mut local = local_models::Service::new(local_models::Config {
        assets: resources.assets.clone(),
        runtime: resources.runtime.clone(),
        backend: resources.backend,
    });
    assert!(local.ensure(profile, true, false));
    let start = Instant::now();
    loop {
        if let Some(event) = local.poll().await {
            match event {
                local_models::Event::Ready { .. } => return local,
                local_models::Event::Failed { error, .. }
                | local_models::Event::Retrying { error, .. } => panic!("Model load: {error}"),
            }
        }
        assert!(start.elapsed() < Duration::from_secs(45));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn complete(service: &mut Service, local: &mut local_models::Service) -> Completion {
    let start = Instant::now();
    loop {
        if let Some(done) = service.poll(local).await.unwrap() {
            return done;
        }
        assert!(start.elapsed() < Duration::from_secs(50));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn alive(pid: u32) -> bool {
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
            return false;
        };
        let running = WaitForSingleObject(handle, 0).0 == 258;
        let _ = CloseHandle(handle);
        running
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "opens an isolated Windows helper; requires local OCR and real CPU vision model"]
async fn responsibility_windows_screen_service_ocr_vision_and_guards() {
    let resources = resources(Backend::Cpu);
    let mut local = loaded(&resources, Profile::Eco).await;
    let pid = local.engine().unwrap().ready().pid;
    let mut service = Service::new(resources);
    let mut fixture = Fixture::open().await;
    let target = fixture.target().unwrap();
    service
        .start(&mut local, target, perception::Request::Ocr)
        .unwrap();
    let ocr = complete(&mut service, &mut local).await.result.unwrap();
    assert_eq!(ocr.route, "ocr");
    assert!(ocr.reply.contains("LOCAL OCR 2026"), "{}", ocr.reply);
    assert_eq!(local.engine().unwrap().ready().pid, pid);
    println!(
        "SCREEN_SERVICE_OCR elapsed_ms={} reply={}",
        ocr.elapsed_ms, ocr.reply
    );
    service
        .start(&mut local, target, perception::Request::Hud)
        .unwrap();
    let guard = complete(&mut service, &mut local).await;
    assert!(guard.kind.gaming);
    assert!(guard.result.unwrap_err().to_string().contains("Deadlock"));
    service
        .start(
            &mut local,
            target,
            perception::Request::Screen("Какого цвета большой прямоугольник в центре?".into()),
        )
        .unwrap();
    let vision = complete(&mut service, &mut local).await.result.unwrap();
    assert_eq!(vision.route, "screen");
    assert_eq!(vision.backend, Some(Backend::Cpu));
    assert!(
        vision.reply.to_lowercase().contains("красн"),
        "{}",
        vision.reply
    );
    println!(
        "SCREEN_SERVICE_VISION elapsed_ms={} reply={}",
        vision.elapsed_ms, vision.reply
    );
    assert_eq!(local.engine().unwrap().ready().pid, pid);
    // Start analysis, then close only the known helper to invalidate the target.
    service
        .start(
            &mut local,
            target,
            perception::Request::Screen("Что видно?".into()),
        )
        .unwrap();
    fixture.0.kill().unwrap();
    fixture.0.wait().unwrap();
    assert!(complete(&mut service, &mut local)
        .await
        .result
        .unwrap_err()
        .to_string()
        .contains("окно сменилось"));
    local.shutdown().await;
    assert!(!alive(pid));
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires NVIDIA CUDA and real Qwen; opens an isolated Windows helper"]
async fn responsibility_windows_screen_service_cuda_handoff_and_cancel() {
    let resources = resources(Backend::Cuda);
    let mut local = loaded(&resources, Profile::Performance).await;
    let pid = local.engine().unwrap().ready().pid;
    assert_eq!(local.engine().unwrap().ready().backend, Backend::Cuda);
    let mut service = Service::new(resources);
    let fixture = Fixture::open().await;
    let target = fixture.target().unwrap();
    service
        .start(&mut local, target, perception::Request::Ocr)
        .unwrap();
    let ocr = complete(&mut service, &mut local).await.result.unwrap();
    println!(
        "SCREEN_SERVICE_CUDA_OCR elapsed_ms={} reply={}",
        ocr.elapsed_ms, ocr.reply
    );
    assert!(ocr.reply.contains("LOCAL OCR 2026"), "{}", ocr.reply);
    assert_eq!(local.engine().unwrap().ready().pid, pid);
    service
        .start(
            &mut local,
            target,
            perception::Request::Game("Контроль окна".into()),
        )
        .unwrap();
    let rejected = complete(&mut service, &mut local).await;
    assert!(rejected.kind.gaming);
    assert!(rejected.gaming_target.is_none());
    assert!(rejected
        .result
        .unwrap_err()
        .to_string()
        .contains("Deadlock"));
    assert_eq!(local.engine().unwrap().ready().pid, pid);
    assert!(
        alive(pid),
        "an unrelated game request displaced the CUDA process"
    );
    service
        .start(
            &mut local,
            target,
            perception::Request::Game("Отменяемая проверка цели".into()),
        )
        .unwrap();
    assert!(service.preflight.is_some() && service.gaming());
    service.cancel().await;
    assert!(!service.busy());
    assert!(service.poll(&mut local).await.unwrap().is_none());
    assert_eq!(local.engine().unwrap().ready().pid, pid);

    // Model a stuck Steam read without actually blocking a disk or waiting.
    let request = perception::Request::Game("Проверка таймаута".into());
    service.preflight = Some(Preflight {
        kind: Kind::of(&request),
        target,
        request,
        deadline: Instant::now(),
        task: Task(tokio::spawn(std::future::pending())),
    });
    let timeout = service.poll(&mut local).await.unwrap().unwrap();
    assert!(timeout.kind.gaming);
    assert!(timeout.result.unwrap_err().to_string().contains("вовремя"));
    assert_eq!(local.engine().unwrap().ready().pid, pid);
    service
        .start(
            &mut local,
            target,
            perception::Request::Screen("Что видно?".into()),
        )
        .unwrap();
    assert!(local.engine().is_none());
    // No yield: abort before the job first polls its resource-release future.
    service.cancel().await;
    assert!(!service.busy());
    assert!(
        !alive(pid),
        "CUDA process survived cancellation of model handoff"
    );
    assert!(service.poll(&mut local).await.unwrap().is_none());
    local.shutdown().await;
    println!("SCREEN_SERVICE_CUDA OCR_kept_model=true vision_handoff_cancel_reaped_process=true");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "opens isolated Windows fixtures and uses bundled OCR without a vision model"]
async fn windows_window_controls_uia_then_client_ocr() {
    let resources = resources(Backend::Cpu);
    let plain = Fixture::open_for_accessibility(false).await;
    let old_target = plain.target().unwrap();
    let answer = perception::run(
        resources.clone(),
        old_target,
        perception::Request::WindowControls,
    )
    .await
    .expect("isolated OCR fallback");
    assert_eq!(answer.route, "screen_ocr_fallback", "{}", answer.reply);
    assert!(answer.reply.contains("LOCAL OCR 2026"), "{}", answer.reply);
    println!("window controls OCR: {} ms", answer.elapsed_ms);

    let controls = Fixture::open_for_accessibility(true).await;
    let target = controls.target().unwrap();
    // UIA succeeds with no assets installed for this request.
    let empty = crate::test_profile::TestProfile::new();
    let local_only = perception::Resources {
        assets: empty.path().to_owned(),
        runtime: empty.path().to_owned(),
        backend: None,
    };
    let answer = perception::run(
        local_only.clone(),
        target,
        perception::Request::WindowControls,
    )
    .await
    .expect("UIA controls");
    assert_eq!(answer.route, "window_uia", "{}", answer.reply);
    assert!(answer.reply.contains("LEX UIA ACTION"), "{}", answer.reply);
    assert!(!answer.reply.contains("LEX HIDDEN ACTION"));
    assert!(!answer.reply.contains("LEX DISABLED ACTION"));
    assert_eq!(controls.target(), Some(target));
    println!("window controls UIA: {} ms", answer.elapsed_ms);
    let numbered = perception::run(
        local_only.clone(),
        target,
        perception::Request::parse("Пронумеруй элементы окна").unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(numbered.route, "window_numbered_controls");
    assert!(numbered.reply.contains("1. Кнопка «LEX UIA ACTION»"));
    assert!(!numbered.reply.contains("HIDDEN") && !numbered.reply.contains("DISABLED"));
    assert_eq!(controls.target(), Some(target));
    let plain = Fixture::open_for_accessibility(false).await;
    let empty = perception::run(
        local_only,
        plain.target().unwrap(),
        perception::Request::NumberedControls,
    )
    .await
    .unwrap();
    assert!(empty.reply.contains("не нашёл доступных элементов"));
    assert!(
        perception::run(resources, old_target, perception::Request::WindowControls)
            .await
            .unwrap_err()
            .to_string()
            .contains("окно сменилось")
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "opens isolated Windows fixtures for read-only UIA and OCR button hints"]
async fn windows_window_button_hints_without_input() {
    use perception::{run, Request};

    let resources = resources(Backend::Cpu);
    let drawn = Fixture::open_for_buttons().await;
    let target = drawn.target().unwrap();
    assert!(crate::screen_accessibility::names(target)
        .unwrap()
        .is_empty());
    let button = Request::parse("Подскажи, где кнопка «Сохранить»?").unwrap();
    let answer = run(resources.clone(), target, button).await.unwrap();
    assert_eq!(answer.route, "window_button_ocr", "{}", answer.reply);
    assert!(answer.reply.contains("справа внизу"), "{}", answer.reply);
    assert!(answer.backend.is_none());
    println!("drawn button OCR: {} ms", answer.elapsed_ms);

    let duplicates = run(
        resources.clone(),
        target,
        Request::FindButton("выбрать".into()),
    )
    .await
    .unwrap();
    assert_eq!(
        duplicates.route, "window_button_ambiguous",
        "{}",
        duplicates.reply
    );
    let missing = run(resources, target, Request::FindButton("отмена".into()))
        .await
        .unwrap();
    assert_eq!(missing.route, "window_button_missing", "{}", missing.reply);

    let native = Fixture::open_for_accessibility(true).await;
    let target = native.target().unwrap();
    let empty = crate::test_profile::TestProfile::new();
    let local_only = perception::Resources {
        assets: empty.path().to_owned(),
        runtime: empty.path().to_owned(),
        backend: None,
    };
    let answer = run(
        local_only,
        target,
        Request::FindButton("LEX UIA ACTION".into()),
    )
    .await
    .unwrap();
    assert_eq!(answer.route, "window_button_uia", "{}", answer.reply);
    assert!(answer.reply.contains("слева вверху"), "{}", answer.reply);
    assert_eq!(native.target(), Some(target));
    println!("native button UIA: {} ms", answer.elapsed_ms);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "opens custom-painted Windows controls with no accessible button or OCR resources"]
async fn windows_window_drawn_icons_without_metadata() {
    use perception::{run, Request};

    let fixture = Fixture::open_fixture("drawn-icons", false).await;
    let target = fixture.target().unwrap();
    let profile = crate::test_profile::TestProfile::new();
    let resources = perception::Resources {
        assets: profile.path().to_owned(),
        runtime: profile.path().to_owned(),
        backend: None,
    };
    for (utterance, location) in [
        ("Где кнопка поиска?", "справа вверху"),
        ("Где значок фильтра?", "справа внизу"),
    ] {
        let request = Request::parse(utterance).unwrap();
        assert!(crate::screen_accessibility::names(target)
            .unwrap()
            .is_empty());
        let answer = run(resources.clone(), target, request).await.unwrap();
        assert_eq!(answer.route, "window_button_icon", "{}", answer.reply);
        assert!(answer.reply.contains(location), "{}", answer.reply);
        assert!(answer.backend.is_none());
        assert_eq!(fixture.target(), Some(target));
        println!("{utterance}: {} ({} ms)", answer.reply, answer.elapsed_ms);
    }
    let flat = Fixture::open_fixture("drawn-icons-flat", false).await;
    let target = flat.target().unwrap();
    let answer = run(
        resources.clone(),
        target,
        Request::parse("Где значок поиска?").unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(answer.route, "window_button_flat_icon", "{}", answer.reply);
    assert!(
        answer.reply.contains("на вертикальной панели"),
        "{}",
        answer.reply
    );
    assert_eq!(flat.target(), Some(target));
    let duplicate = Fixture::open_fixture("drawn-icons-duplicate", false).await;
    let answer = run(
        resources,
        duplicate.target().unwrap(),
        Request::parse("Где значок поиска?").unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(answer.route, "window_button_ambiguous", "{}", answer.reply);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "opens two isolated Windows windows and verifies focus without activation"]
async fn windows_numbered_focus_without_click() {
    use perception::Request;

    let empty = crate::test_profile::TestProfile::new();
    let resources = perception::Resources {
        assets: empty.path().to_owned(),
        runtime: empty.path().to_owned(),
        backend: None,
    };
    let mut local = local_models::Service::new(local_models::Config {
        assets: resources.assets.clone(),
        runtime: resources.runtime.clone(),
        backend: None,
    });
    let mut service = Service::new(resources);
    let fixture = Fixture::open_fixture("numbered-focus", false).await;
    let target = fixture.target().unwrap();
    let mut cursor = windows::Win32::Foundation::POINT::default();
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut cursor) }.unwrap();

    service
        .start(&mut local, target, Request::FocusNumber(2))
        .unwrap();
    assert!(complete(&mut service, &mut local)
        .await
        .result
        .unwrap_err()
        .to_string()
        .contains("Сначала пронумеруйте"));

    service
        .start(&mut local, target, Request::NumberedControls)
        .unwrap();
    let numbered = complete(&mut service, &mut local).await.result.unwrap();
    assert!(
        numbered.reply.contains("1. Кнопка «LEX FIRST»"),
        "{}",
        numbered.reply
    );
    assert!(
        numbered.reply.contains("2. Кнопка «LEX SECOND»"),
        "{}",
        numbered.reply
    );

    service
        .start(&mut local, target, Request::FocusNumber(3))
        .unwrap();
    assert!(complete(&mut service, &mut local)
        .await
        .result
        .unwrap_err()
        .to_string()
        .contains("номер от 1 до 2"));

    for (number, name) in [(2, "LEX SECOND"), (1, "LEX FIRST")] {
        service
            .start(&mut local, target, Request::FocusNumber(number))
            .unwrap();
        let answer = complete(&mut service, &mut local).await.result.unwrap();
        assert_eq!(answer.route, "window_number_focus");
        assert!(answer.reply.contains(name), "{}", answer.reply);
        assert_eq!(
            fixture.target(),
            Some(target),
            "fixture records any button click in its title"
        );
    }
    let mut after = windows::Win32::Foundation::POINT::default();
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut after) }.unwrap();
    assert_eq!(cursor, after, "focus command must not move the cursor");

    let other = Fixture::open_fixture("numbered-focus", false).await;
    service
        .start(&mut local, other.target().unwrap(), Request::FocusNumber(2))
        .unwrap();
    assert!(complete(&mut service, &mut local)
        .await
        .result
        .unwrap_err()
        .to_string()
        .contains("Сначала пронумеруйте"));
    assert!(other.target().is_some());
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "activates only a controlled Windows UI Automation fixture"]
async fn windows_numbered_invoke_once() {
    use perception::Request;

    let profile = crate::test_profile::TestProfile::new();
    let resources = perception::Resources {
        assets: profile.path().to_owned(),
        runtime: profile.path().to_owned(),
        backend: None,
    };
    let mut local = local_models::Service::new(local_models::Config {
        assets: resources.assets.clone(),
        runtime: resources.runtime.clone(),
        backend: None,
    });
    let mut service = Service::new(resources);
    let fixture = Fixture::open_fixture("numbered-invoke", false).await;
    let target = fixture.target().unwrap();
    let request = || Request::parse("Нажми элемент два").unwrap();

    service
        .start(&mut local, target, Request::NumberedControls)
        .unwrap();
    assert!(complete(&mut service, &mut local)
        .await
        .result
        .unwrap()
        .reply
        .contains("2. Кнопка «LEX SECOND»"));
    service
        .start(&mut local, target, Request::InvokeNumber(3))
        .unwrap();
    assert!(complete(&mut service, &mut local)
        .await
        .result
        .unwrap_err()
        .to_string()
        .contains("номер от 1 до 2"));
    assert_eq!(fixture.caption(), "LEX Screen Service QA");

    service
        .start(&mut local, target, Request::NumberedControls)
        .unwrap();
    complete(&mut service, &mut local).await.result.unwrap();
    Arc::get_mut(service.numbered.as_mut().unwrap())
        .unwrap()
        .expires = Instant::now();
    service.start(&mut local, target, request()).unwrap();
    assert!(complete(&mut service, &mut local)
        .await
        .result
        .unwrap_err()
        .to_string()
        .contains("Сначала пронумеруйте"));
    assert_eq!(fixture.caption(), "LEX Screen Service QA");

    service
        .start(&mut local, target, Request::NumberedControls)
        .unwrap();
    complete(&mut service, &mut local).await.result.unwrap();
    let other = Fixture::open_fixture("numbered-invoke", false).await;
    service
        .start(&mut local, other.target().unwrap(), request())
        .unwrap();
    assert!(complete(&mut service, &mut local)
        .await
        .result
        .unwrap_err()
        .to_string()
        .contains("Сначала пронумеруйте"));
    assert_eq!(fixture.caption(), "LEX Screen Service QA");
    assert_eq!(other.caption(), "LEX Screen Service QA");

    let other_target = other.target().unwrap();
    service
        .start(&mut local, other_target, Request::NumberedControls)
        .unwrap();
    complete(&mut service, &mut local).await.result.unwrap();
    service.start(&mut local, other_target, request()).unwrap();
    assert_eq!(
        complete(&mut service, &mut local)
            .await
            .result
            .unwrap()
            .route,
        "window_number_invoke"
    );
    service.start(&mut local, other_target, request()).unwrap();
    assert!(complete(&mut service, &mut local)
        .await
        .result
        .unwrap_err()
        .to_string()
        .contains("Сначала пронумеруйте"));
    let start = Instant::now();
    while other.caption() == "LEX Screen Service QA" && start.elapsed() < Duration::from_secs(2) {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(other.caption(), "LEX Screen Service QA | Clicks: 0/1");
    assert_eq!(fixture.caption(), "LEX Screen Service QA");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "moves and restores the system pointer over an isolated Windows fixture"]
async fn windows_cursor_direction_distance_and_stop_without_click() {
    use crate::cursor::{self, End, Service};
    use windows::Win32::{
        Foundation::RECT,
        UI::WindowsAndMessaging::{GetWindowRect, SetCursorPos},
    };

    let fixture = Fixture::open_fixture("numbered-invoke", false).await;
    let window = fixture.target().unwrap().checked_handle().unwrap();
    let _dpi = crate::screen_capture::Dpi::per_monitor().unwrap();
    let previous = cursor::position().unwrap();
    struct Restore(windows::Win32::Foundation::POINT);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = unsafe { SetCursorPos(self.0.x, self.0.y) };
        }
    }
    let _restore = Restore(previous);
    let mut bounds = RECT::default();
    unsafe {
        GetWindowRect(window, &mut bounds).unwrap();
        SetCursorPos(bounds.left + 120, bounds.top + 120).unwrap();
    }
    let origin = cursor::position().unwrap();
    let mut service = Service::default();
    let mut now = Instant::now();
    for (command, expected) in [
        ("курсор вправо на 40 пикселей", (40, 0)),
        ("курсор вниз на сорок пикселей", (40, 40)),
        ("курсор влево на 40", (0, 40)),
        ("курсор вверх на 40", (0, 0)),
    ] {
        service
            .start(cursor::parse(command).unwrap().unwrap(), now)
            .unwrap();
        let end = (0..30)
            .find_map(|_| {
                now += Duration::from_millis(20);
                service.poll(now).unwrap()
            })
            .expect("motion reaches its requested distance");
        assert_eq!(end, End::Complete);
        let point = cursor::position().unwrap();
        assert_eq!((point.x - origin.x, point.y - origin.y), expected);
    }
    service
        .start(
            cursor::parse("курсор вправо на двести").unwrap().unwrap(),
            now,
        )
        .unwrap();
    now += Duration::from_millis(20);
    assert!(service.poll(now).unwrap().is_none());
    let stopped = cursor::position().unwrap();
    assert!(stopped.x > origin.x && stopped.x < origin.x + 200);
    assert!(cursor::is_stop("Стоп"));
    assert!(service.cancel());
    assert!(service
        .poll(now + Duration::from_secs(2))
        .unwrap()
        .is_none());
    assert_eq!(cursor::position().unwrap(), stopped);
    assert_eq!(fixture.caption(), "LEX Screen Service QA");
}
