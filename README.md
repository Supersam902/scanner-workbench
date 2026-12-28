# Scanner Workbench

Scanner Workbench is a Windows scan tool for generic OBD-II diagnostics. It supports common ELM327-compatible USB, Bluetooth Classic serial, and Wi-Fi (TCP) adapters, plus J2534 pass-through interfaces with a compatible Windows driver. Read trouble codes, emissions readiness, freeze frames, VIN, and live data.

**[Download the Windows installer](https://github.com/Supersam902/scanner-workbench/releases/latest/download/ScannerWorkbenchApp-win-x86-Setup.exe)** · [Portable ZIP and release notes](https://github.com/Supersam902/scanner-workbench/releases/latest)

## Adapter compatibility

| Adapter type | What to look for |
| --- | --- |
| ELM327-compatible USB | A Windows COM port when plugged in |
| ELM327-compatible Bluetooth Classic serial (SPP) | A Windows COM port after pairing |
| ELM327-compatible Wi-Fi | An adapter that accepts ELM327 commands over TCP, with a host and port in its instructions |
| J2534 pass-through | A vendor-supplied 32-bit Windows J2534 04.04 driver |

Open **Connection → Adapter** to choose the adapter type. For J2534, install the vendor's **32-bit Windows 04.04 driver** and use **Automatic** to find an available interface. For USB and Bluetooth Classic serial, choose the adapter's COM port. For Wi-Fi, enter the adapter's TCP host and port. Workbench saves your choice for **Connect** and the DLC voltage readout. Once it verifies an OBD-II reply, **Connect** opens **Trouble codes** and reads stored, pending, and permanent codes and both readiness periods in one sweep. Choose **View readiness** to see the monitor results.

Use **Copy connection report** under **Connection → Adapter** to share the adapter settings, voltage at Connect, and protocol results when troubleshooting.

Check that the adapter supports your vehicle's protocol. Workbench supports ISO 15765 CAN (11-bit and 29-bit), ISO 9141-2, ISO 14230 KWP2000, and SAE J1850 VPW/PWM. ELM327-compatible adapters need automatic OBD-II protocol detection and ECU response headers. Available readings depend on the adapter and the ECUs that respond.

## Scan and save results

- **Overview** runs an emissions scan with stored, pending and permanent codes, readiness since clear and this drive cycle, VIN, and freeze frame.
- **Live data** selects all known PIDs reported by the vehicle by default. **Select all** restores that selection at the top of the page. Click the chart icon beside a reading to graph that signal and ECU, or use **Graph all**. Graph selection has no six-signal limit. The list grows with the readings, and columns resize with the window. Save named PID selections from **Presets** and review readings before and after a marked event in a recording.
- **Trouble codes** offers **Save report** for a printable report and a data file for later comparison. **Clear emissions codes** automatically captures codes, readiness, VIN, and freeze frame, saves the report, then clears emissions codes in one click. Save a follow-up scan to compare results for the same vehicle.
- **Reports** opens a print-ready scan report. Add a work order and technician notes from **Scan review → Notes**. Use **Export scan** and **Import scan** in Scan history to transfer a saved scan and notes in one file. Recordings also export to CSV.

Updates are **manual by default**. First use asks you to keep **Manual updates** or opt into **Automatic updates at startup**; the choice is saved for this installation. Change it later under **Updates**. A manual check downloads an available update when requested and restarts only when you choose. If you opt into automatic updates, the next launch checks and downloads updates, then shows a five-second countdown after the splash and setup finish. Choose **Later** to defer. **Updates** is always visible, includes searchable patch notes for every published version, and turns orange when an update is ready. **Stop diagnostics and restart to update** saves captured work and releases the adapter before restarting. Vehicle data stays in `%LOCALAPPDATA%/ScannerWorkbench`.

Use `--demo` for a practice session and `--data-dir PATH` for separate local storage. See the [Workbench guide](docs/scanner-workbench.txt) and [release documentation](docs/scanner-releases.md).

On first use, create a local profile with your name and preferred speed, airflow, temperature, pressure and distance units. New profiles default to mph, g/s, Fahrenheit, psi and miles. Overview chooses a named greeting each launch: **Hello**, **Greetings**, or **Good morning / Good afternoon / Good evening** for the PC's local time. **Connection → Profiles** lets you create, edit and switch profiles. Each profile keeps its own favorites and PID presets. Live readings, graph scales, the airflow table, freeze frames and new printouts use the selected display units. Switching profiles or saving a unit change redraws existing readings. Pressure and mass flow have independent settings. VE remains a percentage. Recognized monitor measurements and both test limits are converted together. Recordings, CSV and portable scan files retain their original values and units.

Health check reports lead with a customer summary, clear explanations of fault codes and emissions self-checks, and suggested next steps. Missing or historical evidence is identified. Fault snapshots remain linked to the matching code and vehicle computer; detailed on-board test results can be expanded for technical review.

After connection, a bounded background read checks the standard vehicle odometer (PID 01A6). When available and consistent, it fills report mileage using the active profile's distance units. Unsupported, invalid or conflicting readings leave mileage available for manual entry. Trip distance, distance since code clearing and engine-only odometer readings are never substituted. Manually entered mileage is preserved.

## Airflow & VE · Experiment

In Live data, open **Airflow & VE · Experiment** and select the airflow PIDs. Start live manually or use Practice. The table groups measured mass airflow by RPM and absolute MAP for one ECU. **Estimated VE** requires manual confirmation of the current four-stroke engine and displacement, intake temperature and synchronized steady samples. See the [guide](docs/scanner-workbench.txt) for exclusions and timing. This estimate has only been checked with simulated data.

## Build from source

Clone this repository and use a Windows x86 Rust target with a matching MinGW toolchain.

```powershell
cargo build --locked --release --target i686-pc-windows-gnu --bin scanner-workstation
cargo test --locked --target i686-pc-windows-gnu --all-targets
```

### Classic dashboard

Build the classic desktop app with `cargo build --locked --release --bin obd-dashboard`. Select **Serial** for an ELM-compatible adapter that appears as a serial port, or **TCP** and enter the adapter's host and port. For the browser build, install the `wasm32-unknown-unknown` target and run `trunk serve` from the checkout. Open it in a browser with Web Serial. See [adapter implementation notes](docs/adapters.md).

The application uses the [MIT license](LICENSE). Generic OBDb data is licensed under CC BY-SA 4.0. See the [data attribution](data/obdb/ATTRIBUTION.txt).
