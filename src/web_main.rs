//! Web interface entry point for EM100Pro
//!
//! This binary provides the WebAssembly GUI using egui/eframe and WebUSB.

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("rem100-web is a WebAssembly application; build it with trunk");
}

#[cfg(target_arch = "wasm32")]
mod wasm_app {
    use egui::Color32;
    use em100::chips::{ChipDatabase, ChipDesc};
    use em100::device::{Em100, HoldPinState};
    use em100::session::{DeviceSession, DeviceState, parse_address};
    use em100::trace::{TraceEvent, TraceState, decode_spi_trace_reports, trace_display_tail};
    use std::cell::RefCell;
    use std::rc::Rc;
    use wasm_bindgen::JsCast;
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen_futures::spawn_local;
    use web_sys::HtmlInputElement;

    /// Chip info with cached display name
    struct ChipInfo {
        chip: Rc<ChipDesc>,
        display_name: String,
    }

    /// Connection state for async device operations
    #[derive(Default)]
    enum ConnectionState {
        #[default]
        Disconnected,
        Connecting,
        Connected,
        Error(String),
    }

    /// Async operation state
    #[derive(Default)]
    enum AsyncOp {
        #[default]
        Idle,
        InProgress(String),
        Success(String),
        Error(String),
    }

    /// Web app state shared with async tasks
    struct SharedState {
        device: Option<DeviceSession>,
        /// Last state shown while an async operation temporarily owns the
        /// session, or the disconnected default when no session exists.
        in_flight_device_state: DeviceState,
        connection_state: ConnectionState,
        async_op: AsyncOp,
        /// True while an async operation owns the session (the session has
        /// been taken out of `device`). `async_op` doubles as a status message
        /// and can be overwritten by unrelated work such as loading a file, so
        /// it is not a reliable busy indicator on its own.
        device_op_active: bool,
        progress: f32,
        progress_message: String,
        download_data: Option<Vec<u8>>, // data downloaded from device
        pending_file: Option<(String, Vec<u8>)>, // (filename, data) from file picker
        trace_running: bool,
        trace_active: bool,
        trace_generation: u64,
        trace_output: String,
    }

    impl Default for SharedState {
        fn default() -> Self {
            Self {
                device: None,
                in_flight_device_state: DeviceState::default(),
                connection_state: ConnectionState::Disconnected,
                async_op: AsyncOp::Idle,
                device_op_active: false,
                progress: 0.0,
                progress_message: String::new(),
                download_data: None,
                pending_file: None,
                trace_running: false,
                trace_active: false,
                trace_generation: 0,
                trace_output: String::new(),
            }
        }
    }

    impl SharedState {
        fn device_state(&self) -> &DeviceState {
            self.device
                .as_ref()
                .map(DeviceSession::state)
                .unwrap_or(&self.in_flight_device_state)
        }

        fn take_device(&mut self) -> Option<DeviceSession> {
            let device = self.device.take();
            if let Some(device) = device.as_ref() {
                self.in_flight_device_state = device.state().clone();
            }
            self.device_op_active = true;
            device
        }

        fn restore_device(&mut self, device: Option<DeviceSession>) {
            self.in_flight_device_state = device
                .as_ref()
                .map(|device| device.state().clone())
                .unwrap_or_default();
            self.device = device;
            self.device_op_active = false;
        }

        /// Whether an async operation owns the session. Trace capture owns it
        /// through `trace_active` instead.
        fn device_busy(&self) -> bool {
            self.device_op_active || matches!(self.async_op, AsyncOp::InProgress(_))
        }
    }

    /// Web app for EM100Pro control via WebUSB
    pub struct Em100WebApp {
        /// Shared state for async operations
        state: Rc<RefCell<SharedState>>,
        /// Available chips with cached display names
        available_chips: Vec<ChipInfo>,
        /// Chip search query
        chip_search: String,
        /// File data to upload to device
        upload_file_data: Option<Vec<u8>>,
        /// Upload filename
        upload_filename: String,
        /// Start address for upload
        start_address: String,

        /// Compact trace output
        trace_brief: bool,
        /// Address offset applied to trace output
        trace_address_offset: String,
        /// Current panel
        current_panel: Panel,
        /// Status message
        status_message: String,
        /// Status is error
        status_is_error: bool,
    }

    #[derive(Default, PartialEq, Clone, Copy)]
    enum Panel {
        #[default]
        Device,
        Debug,
        Trace,
    }

    impl Em100WebApp {
        pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
            // Load chip database
            let chip_db = ChipDatabase::load_embedded();

            // Wrap chips in Rc and pre-compute display names
            let available_chips: Vec<ChipInfo> = chip_db
                .chips
                .into_iter()
                .map(|chip| {
                    let display_name = format!("{} {}", chip.vendor, chip.name);
                    ChipInfo {
                        chip: Rc::new(chip),
                        display_name,
                    }
                })
                .collect();

            Self {
                state: Rc::new(RefCell::new(SharedState::default())),
                available_chips,
                chip_search: String::new(),
                upload_file_data: None,
                upload_filename: String::new(),
                start_address: "0".to_string(),

                trace_brief: false,
                trace_address_offset: "0".to_string(),
                current_panel: Panel::Device,
                status_message: "Click 'Connect Device' to connect via WebUSB".to_string(),
                status_is_error: false,
            }
        }

        fn request_device(&mut self) {
            let state = self.state.clone();

            // Reset the previous connection state before requesting another
            // device so failed state reads cannot leak stale values.
            {
                let mut state = state.borrow_mut();
                state.restore_device(None);
                state.connection_state = ConnectionState::Connecting;
            }

            spawn_local(async move {
                match Em100::request_device().await {
                    Ok(device_info) => match Em100::open_device(device_info).await {
                        Ok(device) => {
                            let session = DeviceSession::new(device).await;
                            let mut s = state.borrow_mut();
                            s.restore_device(Some(session));
                            s.connection_state = ConnectionState::Connected;
                            s.async_op = AsyncOp::Success("Connected successfully".to_string());
                        }
                        Err(e) => {
                            let mut s = state.borrow_mut();
                            s.restore_device(None);
                            s.connection_state =
                                ConnectionState::Error(format!("Failed to open device: {}", e));
                            s.async_op = AsyncOp::Error(format!("Connection failed: {}", e));
                        }
                    },
                    Err(e) => {
                        let mut s = state.borrow_mut();
                        s.restore_device(None);
                        s.connection_state =
                            ConnectionState::Error(format!("No device selected: {}", e));
                        s.async_op = AsyncOp::Error(format!("Device request failed: {}", e));
                    }
                }
            });
        }

        fn disconnect(&mut self) {
            let mut s = self.state.borrow_mut();
            s.trace_running = false;
            s.trace_active = false;
            s.trace_generation = s.trace_generation.wrapping_add(1);
            s.restore_device(None);
            s.connection_state = ConnectionState::Disconnected;
            s.async_op = AsyncOp::Success("Disconnected".to_string());
        }

        fn set_emulation_state(&mut self, running: bool) {
            if self.state.borrow().trace_active {
                self.state.borrow_mut().async_op = AsyncOp::Error(
                    "Wait for trace capture cleanup before changing emulation state".to_string(),
                );
                return;
            }
            if running
                && self
                    .state
                    .borrow()
                    .device_state()
                    .configured_chip()
                    .is_none()
            {
                self.state.borrow_mut().async_op = AsyncOp::Error(
                    "Select and configure a chip before starting emulation".to_string(),
                );
                return;
            }
            let state = self.state.clone();
            state.borrow_mut().async_op = AsyncOp::InProgress(
                if running {
                    "Starting emulation..."
                } else {
                    "Stopping emulation..."
                }
                .to_string(),
            );

            spawn_local(async move {
                // Take device out of state to avoid holding borrow across await
                let device = {
                    let mut s = state.borrow_mut();
                    s.take_device()
                };

                let (result, device) = if let Some(mut dev) = device {
                    let res = dev.set_emulation_state(running).await;
                    (Some(res), Some(dev))
                } else {
                    (None, None)
                };

                // Put device back and update state
                let mut s = state.borrow_mut();
                s.restore_device(device);
                match result {
                    Some(Ok(_)) => {
                        s.async_op = AsyncOp::Success(
                            if running {
                                "Emulation started"
                            } else {
                                "Emulation stopped"
                            }
                            .to_string(),
                        );
                    }
                    Some(Err(e)) => {
                        s.async_op = AsyncOp::Error(format!("Failed to set state: {}", e));
                    }
                    None => {
                        s.async_op = AsyncOp::Error("No device connected".to_string());
                    }
                }
            });
        }

        fn set_address_mode(&mut self, mode: u8) {
            let state = self.state.clone();
            if state.borrow().trace_active {
                state.borrow_mut().async_op = AsyncOp::Error(
                    "Wait for trace capture cleanup before changing address mode".to_string(),
                );
                return;
            }
            state.borrow_mut().async_op =
                AsyncOp::InProgress(format!("Setting {}-byte address mode...", mode));

            spawn_local(async move {
                // Take device out of state to avoid holding borrow across await
                let device = {
                    let mut s = state.borrow_mut();
                    s.take_device()
                };

                let (result, device) = if let Some(mut dev) = device {
                    let res = dev.set_address_mode(mode, false).await;
                    (Some(res), Some(dev))
                } else {
                    (None, None)
                };

                // Put device back and update state
                let mut s = state.borrow_mut();
                s.restore_device(device);
                match result {
                    Some(Ok(_)) => {
                        s.async_op = AsyncOp::Success(format!("Address mode set to {}-byte", mode));
                    }
                    Some(Err(e)) => {
                        s.async_op = AsyncOp::Error(format!("Failed to set address mode: {}", e));
                    }
                    None => {
                        s.async_op = AsyncOp::Error("No device connected".to_string());
                    }
                }
            });
        }

        fn set_hold_pin(&mut self, hold_state: HoldPinState) {
            let state = self.state.clone();
            if state.borrow().trace_active {
                state.borrow_mut().async_op = AsyncOp::Error(
                    "Wait for trace capture cleanup before changing the hold pin".to_string(),
                );
                return;
            }
            state.borrow_mut().async_op = AsyncOp::InProgress("Setting hold pin...".to_string());

            spawn_local(async move {
                // Take device out of state to avoid holding borrow across await
                let device = {
                    let mut s = state.borrow_mut();
                    s.take_device()
                };

                let (result, device) = if let Some(mut dev) = device {
                    let res = dev.set_hold_pin(hold_state).await;
                    (Some(res), Some(dev))
                } else {
                    (None, None)
                };

                // Put device back and update state
                let mut s = state.borrow_mut();
                s.restore_device(device);
                match result {
                    Some(Ok(_)) => {
                        s.async_op = AsyncOp::Success(format!("Hold pin set to {}", hold_state));
                    }
                    Some(Err(e)) => {
                        s.async_op = AsyncOp::Error(format!("Failed to set hold pin: {}", e));
                    }
                    None => {
                        s.async_op = AsyncOp::Error("No device connected".to_string());
                    }
                }
            });
        }

        fn set_chip(&mut self, chip: Rc<ChipDesc>) {
            let state = self.state.clone();
            if state.borrow().trace_active {
                state.borrow_mut().async_op = AsyncOp::Error(
                    "Wait for trace capture cleanup before changing chips".to_string(),
                );
                return;
            }
            let chip_for_async = chip.clone();
            {
                let mut s = state.borrow_mut();
                s.async_op = AsyncOp::InProgress(format!(
                    "Setting chip to {} {}...",
                    chip.vendor, chip.name
                ));
            }

            spawn_local(async move {
                // Take device out of state to avoid holding borrow across await
                let device = {
                    let mut s = state.borrow_mut();
                    s.take_device()
                };

                let (result, device) = if let Some(mut dev) = device {
                    let res = dev.stop_and_configure_chip(&chip_for_async).await;
                    (Some(res), Some(dev))
                } else {
                    (None, None)
                };

                // Put device back and update state
                let mut s = state.borrow_mut();
                s.restore_device(device);
                match result {
                    Some(Ok(_)) => {
                        let address_mode = s.device_state().address_mode();
                        s.async_op = AsyncOp::Success(format!(
                            "Chip set to {} {} ({}-byte addressing)",
                            chip_for_async.vendor, chip_for_async.name, address_mode
                        ));
                    }
                    Some(Err(e)) => {
                        s.async_op = AsyncOp::Error(format!("Failed to set chip: {}", e));
                    }
                    None => {
                        s.async_op = AsyncOp::Error("No device connected".to_string());
                    }
                }
            });
        }

        fn start_trace(&mut self, ctx: &egui::Context) {
            let address_offset = match parse_hex(&self.trace_address_offset) {
                Some(offset) => offset,
                None => {
                    self.state.borrow_mut().async_op =
                        AsyncOp::Error("Invalid trace address offset".to_string());
                    return;
                }
            };

            let generation = {
                let mut s = self.state.borrow_mut();
                if s.device_op_active {
                    s.async_op = AsyncOp::Error(
                        "Wait for the current device operation to finish before tracing"
                            .to_string(),
                    );
                    return;
                }
                if s.device_state().configured_chip().is_none() {
                    s.async_op = AsyncOp::Error(
                        "Select and configure a chip before starting trace capture".to_string(),
                    );
                    return;
                }
                if s.trace_active {
                    return;
                }
                // Reserve the session while checking hardware, but don't mark
                // trace capture active until the device confirms it is running.
                s.trace_generation = s.trace_generation.wrapping_add(1);
                s.device_op_active = true;
                s.async_op = AsyncOp::InProgress("Checking emulation state...".to_string());
                s.trace_generation
            };

            let state = self.state.clone();
            let repaint = ctx.clone();
            let brief = self.trace_brief;
            let address_mode = self.state.borrow().device_state().address_mode();
            spawn_local(async move {
                let mut device = state.borrow_mut().device.take();
                let running = match device.as_mut() {
                    Some(device) => device.refresh_emulation_state().await,
                    None => Err(em100::Error::DeviceNotFound),
                };
                {
                    let mut s = state.borrow_mut();
                    if s.trace_generation != generation {
                        repaint.request_repaint();
                        return;
                    }
                    s.restore_device(device);
                    match running {
                        Ok(true) => {
                            s.trace_running = true;
                            s.trace_active = true;
                            s.async_op =
                                AsyncOp::InProgress("Starting SPI trace capture...".to_string());
                        }
                        Ok(false) => {
                            s.async_op = AsyncOp::Error(
                                "Start emulation before starting trace capture".to_string(),
                            );
                            repaint.request_repaint();
                            return;
                        }
                        Err(error) => {
                            s.async_op = AsyncOp::Error(format!(
                                "Could not confirm emulation state: {error}"
                            ));
                            repaint.request_repaint();
                            return;
                        }
                    }
                }

                let mut device = state.borrow_mut().device.take();
                let reset_result = match device.as_mut() {
                    Some(device) => device.reset_spi_trace().await,
                    None => Err(em100::Error::DeviceNotFound),
                };
                {
                    let mut s = state.borrow_mut();
                    if s.trace_generation != generation {
                        repaint.request_repaint();
                        return;
                    }
                    s.device = device;
                }

                if let Err(error) = reset_result {
                    let mut s = state.borrow_mut();
                    s.trace_running = false;
                    s.trace_active = false;
                    s.async_op = AsyncOp::Error(format!("Failed to start trace: {error}"));
                    repaint.request_repaint();
                    return;
                }

                state.borrow_mut().async_op =
                    AsyncOp::Success("SPI trace capture started".to_string());
                let mut decoder = TraceState::new(brief, address_mode);
                let mut capture_error = None;

                loop {
                    let keep_running = {
                        let s = state.borrow();
                        s.trace_running && s.trace_generation == generation
                    };
                    if !keep_running {
                        break;
                    }

                    let mut device = state.borrow_mut().device.take();
                    let reports = match device.as_mut() {
                        Some(device) => device.read_spi_trace_reports().await,
                        None => Err(em100::Error::DeviceNotFound),
                    };
                    {
                        let mut s = state.borrow_mut();
                        if s.trace_generation != generation {
                            repaint.request_repaint();
                            return;
                        }
                        s.device = device;
                        if !s.trace_running {
                            break;
                        }
                    }

                    match reports.and_then(|reports| {
                        decode_spi_trace_reports(&reports, &mut decoder, address_offset)
                    }) {
                        Ok(events) => {
                            let output: String = events
                                .into_iter()
                                .filter_map(|event| match event {
                                    TraceEvent::Output(output) => Some(output),
                                    TraceEvent::Timestamp => None,
                                })
                                .collect();
                            if output.is_empty() {
                                // Idle bus: back off instead of hammering WebUSB.
                                em100::usb::sleep_ms(10).await;
                            } else {
                                let mut s = state.borrow_mut();
                                s.trace_output.push_str(&output);
                                trim_trace_output(&mut s.trace_output);
                            }
                        }
                        Err(error) => {
                            state.borrow_mut().trace_running = false;
                            capture_error = Some(error);
                            break;
                        }
                    }
                    repaint.request_repaint();
                }

                let mut device = state.borrow_mut().device.take();
                if let Some(device) = device.as_mut() {
                    let _ = device.reset_spi_trace().await;
                }
                let mut s = state.borrow_mut();
                if s.trace_generation != generation {
                    repaint.request_repaint();
                    return;
                }
                s.device = device;
                s.trace_running = false;
                s.trace_active = false;
                s.async_op = match capture_error {
                    Some(error) => AsyncOp::Error(format!("Trace capture failed: {error}")),
                    None => AsyncOp::Success("SPI trace capture stopped".to_string()),
                };
                repaint.request_repaint();
            });
        }

        fn stop_trace(&mut self) {
            let mut s = self.state.borrow_mut();
            if s.trace_running {
                s.trace_running = false;
                s.async_op = AsyncOp::InProgress("Stopping SPI trace capture...".to_string());
            }
        }

        fn select_file(&mut self) {
            let state = self.state.clone();

            // Create a file input element
            let window = web_sys::window().expect("no window");
            let document = window.document().expect("no document");
            let input: HtmlInputElement = document
                .create_element("input")
                .expect("failed to create input")
                .dyn_into()
                .expect("not an input element");

            input.set_type("file");
            input.set_accept(".bin,.rom,.img,*");

            // Set up event handler for file selection
            let onchange = Closure::wrap(Box::new(move |event: web_sys::Event| {
                let input: HtmlInputElement = event.target().unwrap().dyn_into().unwrap();
                if let Some(files) = input.files() {
                    if let Some(file) = files.get(0) {
                        let filename = file.name();
                        let state = state.clone();

                        spawn_local(async move {
                            // Read file as array buffer
                            let array_buffer =
                                wasm_bindgen_futures::JsFuture::from(file.array_buffer())
                                    .await
                                    .expect("failed to read file");

                            let uint8_array = js_sys::Uint8Array::new(&array_buffer);
                            let data = uint8_array.to_vec();

                            let mut s = state.borrow_mut();
                            s.pending_file = Some((filename, data));
                            // Do not clobber a running device operation's status;
                            // `update` still reports the loaded file.
                            if !s.device_busy() {
                                s.async_op = AsyncOp::Success("File loaded".to_string());
                            }
                        });
                    }
                }
            }) as Box<dyn FnMut(_)>);

            input.set_onchange(Some(onchange.as_ref().unchecked_ref()));
            onchange.forget(); // Keep the closure alive

            // Trigger the file dialog
            input.click();
        }

        fn upload_to_device(&mut self) {
            let data = match &self.upload_file_data {
                Some(d) => d.clone(),
                None => return,
            };

            let start_addr = match parse_address(&self.start_address) {
                Ok(address) => address,
                Err(error) => {
                    self.state.borrow_mut().async_op = AsyncOp::Error(error.to_string());
                    return;
                }
            };
            let state = self.state.clone();

            {
                let mut s = state.borrow_mut();
                s.progress = 0.0;
                s.progress_message = "Uploading to device...".to_string();
                s.async_op = AsyncOp::InProgress("Uploading data to device...".to_string());
            }

            spawn_local(async move {
                // Take device out of state to avoid holding borrow across await
                let device = {
                    let mut s = state.borrow_mut();
                    s.take_device()
                };

                let (result, device) = if let Some(mut dev) = device {
                    let progress_state = state.clone();
                    let mut progress = move |done: usize, total: usize| {
                        progress_state.borrow_mut().progress = done as f32 / total.max(1) as f32;
                    };
                    let res = dev
                        .stop_and_write_memory(&data, start_addr, Some(&mut progress))
                        .await;
                    (Some(res), Some(dev))
                } else {
                    (None, None)
                };

                // Put device back and update state
                let mut s = state.borrow_mut();
                s.restore_device(device);
                s.progress_message.clear();
                match result {
                    Some(Ok(_)) => {
                        s.progress = 1.0;
                        s.async_op = AsyncOp::Success(
                            "Upload complete. Emulation stopped - press Start to resume."
                                .to_string(),
                        );
                    }
                    Some(Err(e)) => {
                        s.progress = 0.0;
                        s.async_op = AsyncOp::Error(format!("Upload failed: {}", e));
                    }
                    None => {
                        s.progress = 0.0;
                        s.async_op = AsyncOp::Error("No device connected".to_string());
                    }
                }
            });
        }

        fn download_from_device(&mut self) {
            let size = self
                .state
                .borrow()
                .device_state()
                .configured_chip()
                .map(|chip| chip.size as usize)
                .unwrap_or(0x4000000);

            let state = self.state.clone();

            {
                let mut s = state.borrow_mut();
                s.progress = 0.0;
                s.progress_message = "Downloading from device...".to_string();
                s.async_op = AsyncOp::InProgress("Downloading data from device...".to_string());
            }

            spawn_local(async move {
                // Take device out of state to avoid holding borrow across await
                let device = {
                    let mut s = state.borrow_mut();
                    s.take_device()
                };

                let (result, device) = if let Some(mut dev) = device {
                    let progress_state = state.clone();
                    let mut progress = move |done: usize, total: usize| {
                        progress_state.borrow_mut().progress = done as f32 / total.max(1) as f32;
                    };
                    let res = dev.read_memory(0, size, Some(&mut progress)).await;
                    (Some(res), Some(dev))
                } else {
                    (None, None)
                };

                // Put device back and update state
                let mut s = state.borrow_mut();
                s.restore_device(device);
                s.progress_message.clear();
                match result {
                    Some(Ok(data)) => {
                        s.progress = 1.0;
                        s.download_data = Some(data);
                        s.async_op = AsyncOp::Success("Download complete".to_string());
                    }
                    Some(Err(e)) => {
                        s.progress = 0.0;
                        s.async_op = AsyncOp::Error(format!("Download failed: {}", e));
                    }
                    None => {
                        s.progress = 0.0;
                        s.async_op = AsyncOp::Error("No device connected".to_string());
                    }
                }
            });
        }

        /// Save data to a file using browser download
        fn save_file_browser(data: &[u8], filename: &str) {
            let uint8_array = js_sys::Uint8Array::from(data);
            let array = js_sys::Array::new();
            array.push(&uint8_array.buffer());

            let options = web_sys::BlobPropertyBag::new();
            options.set_type("application/octet-stream");

            let blob =
                web_sys::Blob::new_with_u8_array_sequence_and_options(&array, &options).unwrap();

            let url = web_sys::Url::create_object_url_with_blob(&blob).unwrap();

            let window = web_sys::window().unwrap();
            let document = window.document().unwrap();
            let a = document
                .create_element("a")
                .unwrap()
                .dyn_into::<web_sys::HtmlAnchorElement>()
                .unwrap();

            a.set_href(&url);
            a.set_download(filename);
            a.style().set_property("display", "none").unwrap();

            let body = document.body().unwrap();
            body.append_child(&a).unwrap();
            a.click();
            body.remove_child(&a).unwrap();

            web_sys::Url::revoke_object_url(&url).unwrap();
        }

        /// Render device panel
        fn device_panel(&mut self, ui: &mut egui::Ui) {
            ui.heading("Device");
            ui.separator();

            let state = self.state.borrow();
            let is_connected = matches!(state.connection_state, ConnectionState::Connected);
            let is_connecting = matches!(state.connection_state, ConnectionState::Connecting);
            let disconnect_busy = !state.trace_active && state.device_busy();
            drop(state);

            // Connect/disconnect buttons
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !is_connected && !is_connecting,
                        egui::Button::new("Connect Device"),
                    )
                    .clicked()
                {
                    self.request_device();
                }
                if ui
                    .add_enabled(
                        is_connected && !disconnect_busy,
                        egui::Button::new("Disconnect"),
                    )
                    .clicked()
                {
                    self.disconnect();
                }
                if is_connecting {
                    ui.spinner();
                    ui.label("Connecting...");
                }
            });

            // Connection status
            let state = self.state.borrow();
            match &state.connection_state {
                ConnectionState::Disconnected => {
                    ui.label("No device connected");
                }
                ConnectionState::Connecting => {
                    ui.label("Requesting device access...");
                }
                ConnectionState::Connected => {
                    ui.label(egui::RichText::new("Connected").color(Color32::GREEN));
                }
                ConnectionState::Error(e) => {
                    ui.label(egui::RichText::new(format!("Error: {}", e)).color(Color32::RED));
                    ui.add_space(4.0);
                    ui.label("On Linux, ensure udev rules grant access to the EM100:");
                    ui.code(
                        "echo 'SUBSYSTEM==\"usb\", ATTR{idVendor}==\"04b4\", \
                         ATTR{idProduct}==\"1235\", MODE=\"0666\", TAG+=\"uaccess\"' \
                         | sudo tee /etc/udev/rules.d/99-em100.rules\n\
                         sudo udevadm control --reload-rules && sudo udevadm trigger",
                    );
                    ui.label("Then unplug and replug the EM100.");
                }
            }

            let device_state = state.device_state();
            let device_info = device_state.info().cloned();
            let is_running = device_state.is_running();
            let hold_pin_state = device_state.hold_pin_state();
            let configured_chip = device_state.configured_chip().cloned();
            let address_mode = device_state.address_mode();

            // Device info
            if let Some(ref info) = device_info {
                ui.add_space(16.0);
                ui.separator();
                ui.heading("Device Information");

                egui::Grid::new("device_info_grid")
                    .num_columns(2)
                    .spacing([20.0, 4.0])
                    .show(ui, |ui| {
                        ui.label("Serial:");
                        ui.label(&info.serial);
                        ui.end_row();

                        ui.label("Hardware:");
                        ui.label(format!(
                            "{} (0x{:02x})",
                            info.hw_version, info.hw_version_raw
                        ));
                        ui.end_row();

                        ui.label("MCU Version:");
                        ui.label(&info.mcu_version);
                        ui.end_row();

                        ui.label("FPGA Version:");
                        ui.label(&info.fpga_version);
                        ui.end_row();
                    });
            }

            let chip_configured = configured_chip.is_some();
            let trace_active = state.trace_active;
            let is_busy = state.device_busy();
            drop(state);

            // Control panel
            if is_connected {
                ui.add_space(16.0);
                ui.separator();
                ui.heading("Control");

                ui.label(egui::RichText::new("1. Select and configure the flash chip").strong());

                let mut chip_to_set: Option<Rc<ChipDesc>> = None;
                let popup_id = ui.make_persistent_id("chip_selector_popup");
                let selected_text = if let Some(ref chip) = configured_chip {
                    format!("{} {} ({} bytes)", chip.vendor, chip.name, chip.size)
                } else {
                    "Select chip...".to_string()
                };
                let response = ui.add_enabled(
                    !is_busy && !trace_active,
                    egui::Button::new(egui::RichText::new(format!("{} ▼", selected_text)))
                        .min_size(egui::vec2(500.0, 0.0)),
                );
                let search_field_id = ui.make_persistent_id("chip_search_field");
                egui::Popup::from_toggle_button_response(&response)
                    .id(popup_id)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        ui.set_min_width(500.0);
                        let search_response = ui.add(
                            egui::TextEdit::singleline(&mut self.chip_search)
                                .id(search_field_id)
                                .hint_text("Search chips..."),
                        );
                        search_response.request_focus();
                        ui.separator();
                        let search_lower = self.chip_search.to_lowercase();
                        egui::ScrollArea::vertical()
                            .max_height(500.0)
                            .show(ui, |ui| {
                                for chip_info in &self.available_chips {
                                    if search_lower.is_empty()
                                        || chip_info
                                            .display_name
                                            .to_lowercase()
                                            .contains(&search_lower)
                                    {
                                        let is_selected = configured_chip
                                            .as_ref()
                                            .map(|chip| {
                                                chip.vendor == chip_info.chip.vendor
                                                    && chip.name == chip_info.chip.name
                                            })
                                            .unwrap_or(false);
                                        if ui
                                            .selectable_label(is_selected, &chip_info.display_name)
                                            .clicked()
                                        {
                                            chip_to_set = Some(Rc::clone(&chip_info.chip));
                                            egui::Popup::close_id(ui.ctx(), popup_id);
                                        }
                                    }
                                }
                            });
                    });
                if let Some(chip) = chip_to_set {
                    self.set_chip(chip);
                }

                if let Some((inferred_mode, size_mib)) = configured_chip
                    .as_ref()
                    .map(|chip| (chip.default_address_mode(), chip.size / (1024 * 1024)))
                {
                    ui.label(format!(
                        "Addressing: {}-byte (selected automatically for this chip)",
                        address_mode
                    ));
                    ui.collapsing("Advanced addressing override", |ui| {
                        ui.label(format!(
                            "The chip database does not describe addressing capabilities; {}-byte is inferred from the {} MiB capacity.",
                            inferred_mode,
                            size_mib
                        ));
                        let mut requested_mode = address_mode;
                        ui.add_enabled_ui(!is_busy && !trace_active, |ui| {
                            ui.horizontal(|ui| {
                                ui.selectable_value(&mut requested_mode, 3, "3-byte");
                                ui.selectable_value(&mut requested_mode, 4, "4-byte");
                            });
                        });
                        if requested_mode != address_mode {
                            self.set_address_mode(requested_mode);
                        }
                    });
                } else {
                    ui.label(
                        egui::RichText::new("Select a chip to enable emulation and trace capture.")
                            .italics(),
                    );
                }

                ui.add_space(12.0);
                ui.label(egui::RichText::new("2. Start emulation").strong());

                ui.horizontal(|ui| {
                    ui.label("Emulation:");
                    let start = ui.add_enabled(
                        is_running == Some(false) && chip_configured && !is_busy && !trace_active,
                        egui::Button::new("Start"),
                    );
                    if start.clicked() {
                        self.set_emulation_state(true);
                    }
                    if !chip_configured {
                        start.on_disabled_hover_text("Select and configure a chip first");
                    }
                    if ui
                        .add_enabled(
                            is_running == Some(true) && !is_busy && !trace_active,
                            egui::Button::new("Stop"),
                        )
                        .clicked()
                    {
                        self.set_emulation_state(false);
                    }

                    let status_text = match is_running {
                        Some(true) => egui::RichText::new("Running").color(Color32::GREEN),
                        Some(false) => egui::RichText::new("Stopped").color(Color32::RED),
                        None => egui::RichText::new("Unknown").color(Color32::GRAY),
                    };
                    ui.label(status_text);
                });

                ui.add_space(8.0);

                let mut hold_pin_to_set: Option<HoldPinState> = None;
                ui.add_enabled_ui(
                    !is_busy && !trace_active && hold_pin_state.is_some(),
                    |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Hold Pin:");
                            egui::ComboBox::from_id_salt("hold_pin")
                                .selected_text(match hold_pin_state {
                                    Some(state) => format!("{}", state),
                                    None => "Unknown".to_string(),
                                })
                                .show_ui(ui, |ui| {
                                    if ui
                                        .selectable_label(
                                            hold_pin_state == Some(HoldPinState::Float),
                                            "Float",
                                        )
                                        .clicked()
                                    {
                                        hold_pin_to_set = Some(HoldPinState::Float);
                                    }
                                    if ui
                                        .selectable_label(
                                            hold_pin_state == Some(HoldPinState::Low),
                                            "Low",
                                        )
                                        .clicked()
                                    {
                                        hold_pin_to_set = Some(HoldPinState::Low);
                                    }
                                    if ui
                                        .selectable_label(
                                            hold_pin_state == Some(HoldPinState::Input),
                                            "Input",
                                        )
                                        .clicked()
                                    {
                                        hold_pin_to_set = Some(HoldPinState::Input);
                                    }
                                });
                        });
                    },
                );
                if let Some(new_state) = hold_pin_to_set {
                    self.set_hold_pin(new_state);
                }

                // Memory operations section
                ui.add_space(16.0);
                ui.separator();
                ui.heading("Memory");

                // Get progress state
                let state = self.state.borrow();
                let progress = state.progress;
                let progress_message = state.progress_message.clone();
                let is_busy = state.device_busy() || state.trace_active;
                let download_data_len = state.download_data.as_ref().map(|d| d.len());
                drop(state);

                // Upload to Device
                ui.label("Upload to Device:");
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!is_busy, egui::Button::new("Select File..."))
                        .clicked()
                    {
                        self.select_file();
                    }
                    if !self.upload_filename.is_empty() {
                        ui.label(&self.upload_filename);
                        if let Some(ref data) = self.upload_file_data {
                            ui.label(format!("({} bytes)", data.len()));
                        }
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Start Address:");
                    ui.text_edit_singleline(&mut self.start_address);
                });

                ui.horizontal(|ui| {
                    let can_upload = self.upload_file_data.is_some() && !is_busy;
                    if ui
                        .add_enabled(can_upload, egui::Button::new("Upload"))
                        .clicked()
                    {
                        self.upload_to_device();
                    }
                    if is_busy && progress > 0.0 && progress < 1.0 {
                        ui.spinner();
                    }
                });

                ui.add_space(8.0);
                ui.separator();

                // Download from Device
                ui.label("Download from Device:");
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!is_busy, egui::Button::new("Download"))
                        .clicked()
                    {
                        self.download_from_device();
                    }
                    if let Some(len) = download_data_len {
                        ui.label(format!("{} bytes", len));
                        if ui.button("Save As...").clicked() {
                            if let Some(data) = self.state.borrow().download_data.as_ref() {
                                let filename = configured_chip
                                    .as_ref()
                                    .map(|c| format!("{}.bin", c.name))
                                    .unwrap_or_else(|| "memory.bin".to_string());
                                Self::save_file_browser(data, &filename);
                            }
                        }
                    }
                    if is_busy && progress > 0.0 && progress < 1.0 {
                        ui.spinner();
                    }
                });

                // Progress bar
                if is_busy && progress > 0.0 && progress < 1.0 {
                    ui.add_space(8.0);
                    ui.add(egui::ProgressBar::new(progress).text(&progress_message));
                }
            }
        }

        fn trace_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
            ui.heading("SPI Trace");
            ui.separator();

            let state = self.state.borrow();
            let is_connected = matches!(state.connection_state, ConnectionState::Connected);
            let chip_configured = state.device_state().configured_chip().is_some();
            let trace_running = state.trace_running;
            let trace_active = state.trace_active;
            let is_busy = state.device_busy();
            drop(state);

            if !is_connected {
                ui.label("Connect to a device first.");
                return;
            }

            ui.horizontal(|ui| {
                let start = ui.add_enabled(
                    !trace_active && chip_configured && !is_busy,
                    egui::Button::new("Start Trace"),
                );
                if start.clicked() {
                    self.start_trace(ctx);
                }
                if !chip_configured {
                    start.on_disabled_hover_text("Select and configure a chip first");
                }
                if ui
                    .add_enabled(trace_running, egui::Button::new("Stop Trace"))
                    .clicked()
                {
                    self.stop_trace();
                }
                if ui.button("Clear").clicked() {
                    self.state.borrow_mut().trace_output.clear();
                }
            });

            ui.horizontal(|ui| {
                ui.add_enabled_ui(!trace_active, |ui| {
                    ui.checkbox(&mut self.trace_brief, "Brief");
                    ui.label("Address offset:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.trace_address_offset)
                            .desired_width(120.0),
                    );
                });
            });

            if !chip_configured {
                ui.label(
                    egui::RichText::new(
                        "Select a chip on the Device tab before capturing a trace.",
                    )
                    .italics(),
                );
            }

            ui.add_space(8.0);
            egui::ScrollArea::vertical()
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    let state = self.state.borrow();
                    let mut output = trace_display_tail(&state.trace_output);

                    ui.add(
                        egui::TextEdit::multiline(&mut output)
                            .font(egui::TextStyle::Monospace)
                            .desired_width(f32::INFINITY)
                            .interactive(false),
                    );
                });
        }

        /// Render debug panel
        fn debug_panel(&mut self, ui: &mut egui::Ui) {
            ui.heading("Debug Information");
            ui.separator();

            let state = self.state.borrow();
            let is_connected = matches!(state.connection_state, ConnectionState::Connected);
            drop(state);

            if !is_connected {
                ui.label("Connect to a device first.");
                return;
            }

            ui.label("Debug panel - voltage readings and FPGA registers coming soon.");
        }
    }

    impl eframe::App for Em100WebApp {
        fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
            // Check for pending file from file picker
            if let Ok(mut state) = self.state.try_borrow_mut() {
                if let Some((filename, data)) = state.pending_file.take() {
                    self.status_message = format!("Loaded {} ({} bytes)", filename, data.len());
                    self.status_is_error = false;
                    self.upload_filename = filename;
                    self.upload_file_data = Some(data);
                }
            }

            // Update status from async operations
            {
                let state = self.state.borrow();
                match &state.async_op {
                    AsyncOp::Idle => {}
                    AsyncOp::InProgress(msg) => {
                        self.status_message = msg.clone();
                        self.status_is_error = false;
                    }
                    AsyncOp::Success(msg) => {
                        self.status_message = msg.clone();
                        self.status_is_error = false;
                    }
                    AsyncOp::Error(msg) => {
                        self.status_message = msg.clone();
                        self.status_is_error = true;
                    }
                }
            }

            // Top panel with navigation
            egui::TopBottomPanel::top("top_panel").show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("EM100Pro Web Interface");
                    ui.separator();

                    ui.selectable_value(&mut self.current_panel, Panel::Device, "Device");
                    ui.selectable_value(&mut self.current_panel, Panel::Trace, "Trace");
                    ui.selectable_value(&mut self.current_panel, Panel::Debug, "Debug");
                });
            });

            // Bottom panel with status
            egui::TopBottomPanel::bottom("bottom_panel").show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let color = if self.status_is_error {
                        Color32::RED
                    } else {
                        Color32::GREEN
                    };
                    ui.label(egui::RichText::new(&self.status_message).color(color));
                });
            });

            // Central panel
            egui::CentralPanel::default().show(ctx, |ui| match self.current_panel {
                Panel::Device => self.device_panel(ui),
                Panel::Trace => self.trace_panel(ui, ctx),
                Panel::Debug => self.debug_panel(ui),
            });

            // Request repaint while async operations are in progress
            let state = self.state.borrow();
            if state.device_busy()
                || matches!(state.connection_state, ConnectionState::Connecting)
                || state.trace_active
            {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
        }
    }

    fn trim_trace_output(output: &mut String) {
        const MAX_TRACE_OUTPUT: usize = 2 * 1024 * 1024;
        if output.len() <= MAX_TRACE_OUTPUT {
            return;
        }
        let excess = output.len() - MAX_TRACE_OUTPUT;
        let boundary = output[excess..]
            .find('\n')
            .map(|offset| excess + offset + 1)
            .unwrap_or(excess);
        output.drain(..boundary);
    }

    /// Parse hex string (with or without 0x prefix)
    fn parse_hex(s: &str) -> Option<u64> {
        let s = s.trim();
        if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            u64::from_str_radix(hex, 16).ok()
        } else {
            s.parse().ok()
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {
    use wasm_bindgen::JsCast;

    // Redirect panic messages to the console
    console_error_panic_hook::set_once();

    // Redirect tracing to the console
    tracing_wasm::set_as_global_default();

    let web_options = eframe::WebOptions::default();

    wasm_bindgen_futures::spawn_local(async {
        let canvas = web_sys::window()
            .expect("no window")
            .document()
            .expect("no document")
            .get_element_by_id("em100_canvas")
            .expect("no canvas element")
            .dyn_into::<web_sys::HtmlCanvasElement>()
            .expect("not a canvas element");

        eframe::WebRunner::new()
            .start(
                canvas,
                web_options,
                Box::new(|cc| Ok(Box::new(wasm_app::Em100WebApp::new(cc)))),
            )
            .await
            .expect("failed to start eframe");
    });
}
