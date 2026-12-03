# Homehub

Homehub 0.2 reads solar telemetry over the LAN or from DeyeCloud, stores it in SQLite and serves a local dashboard. Homehub can launch a native add-on from a local recipe and can generate Docker Compose projects for selected Home Assistant add-ons.

## Run the demo

~~~sh
cargo build --locked --release
./target/release/homehub serve --demo
~~~

Open http://127.0.0.1:8080. The demo generates a day of simulated readings in memory. The dashboard shows live power and battery status, a chart, estimated kWh, coverage and CSV export. The dashboard listens on loopback and uses local assets. For a remote Linux host, use SSH local port forwarding.

## Connect DeyeCloud

Create an API application in the [DeyeCloud developer portal](https://developer.deyecloud.com/). On the machine that will run Homehub, save a private JSON file such as `.homehub/deye-cloud.json`. Use the account that can see your station. Set `region` to `eu` for EMEA or `us` for the US API. For a business account, include the numeric `company_id` if required. [Deye's official authentication sample](https://github.com/DeyeCloudDevelopers/deye-openapi-client-sample-code/blob/master/clientcode/account/obtain_token.py)

~~~json
{
  "app_id": "",
  "app_secret": "",
  "email": "",
  "password": "",
  "region": "eu",
  "station_id": null,
  "interval_seconds": 300
}
~~~

~~~sh
chmod 600 .homehub/deye-cloud.json
./target/release/homehub deye-cloud --config .homehub/deye-cloud.json --list-stations
# Enter the desired station's id as station_id in the config file
./target/release/homehub deye-cloud --config .homehub/deye-cloud.json --once
./target/release/homehub deye-cloud --config .homehub/deye-cloud.json --db .homehub/deye-cloud.sqlite
# In a second terminal
./target/release/homehub serve --db .homehub/deye-cloud.sqlite --stale-after 600
~~~

The collector signs in to DeyeCloud and makes read-only station requests. It retains the vendor's observation time and stores each advancing snapshot once. Grid power is optional. After comparing the API with known import and export readings in DeyeCloud, set `"grid": {"field": "wire_power", "positive_is": "import"}` using the verified field (`wire_power` or `grid_power`) and direction (`import` or `export`). When cloud snapshots arrive more than 60 seconds apart, the chart and CSV show the readings and the dashboard skips those gaps in its energy estimates. Vendor energy totals are pending. [Deye station response](https://developer.deyecloud.com/openmcp/docs/deye-open-mcp-tools.html#station_latest)

## Collect over the LAN

The collector supports Modbus TCP and Solarman V5 over TCP. It sends Modbus read holding/input register requests. Set the logger's LAN address, TCP port, Modbus unit, and a register profile matching the inverter model and firmware. For Solarman V5, use a transport object such as {"kind":"solarman_v5","logger_serial":123456789}. The serial belongs to the logger and should stay in your local configuration. The placeholder addresses in [the mock config](examples/collector.mock.json) belong to the simulated device and must be replaced with a verified register map for actual hardware. [Deye product manuals](https://www.deyeinverter.com/download/product-manual/) · [Modbus specifications](https://www.modbus.org/modbus-specifications) · [Solarman framing](https://pysolarmanv5.readthedocs.io/en/stable/solarmanv5_protocol.html)

~~~sh
mkdir -p .homehub
./target/release/homehub collect --config .homehub/inverter.json --once
./target/release/homehub collect --config .homehub/inverter.json --db .homehub/solar.sqlite
# In a second terminal
./target/release/homehub serve --db .homehub/solar.sqlite
~~~

Use --once to check readings against the inverter display before starting the continuous collector. The continuous process backs off after connection failures. It can be run as a foreground systemd service on Linux. Direct serial RS485 is a future transport. An existing Modbus TCP gateway can be used today.

The source ID stays fixed for a SQLite database. Samples must use telemetry version 1. Timestamps are Unix seconds. Positive grid watts mean import, positive battery watts mean discharge, and null means unavailable. Repeat pv_w register readings to sum multiple PV inputs. Scaling and word order belong to the local profile. Unsupported values may be marked with invalid_raw. A separate adapter can emit the same JSON format over standard output and pipe it to the engine:

~~~sh
printf '{"version":1,"source":"external-deye","timestamp":%s,"metrics":{"pv_w":920,"grid_w":-140,"soc_pct":68}}\n' "$(date +%s)" |
  ./target/release/homehub ingest --db .homehub/external.sqlite
~~~

The API exposes /api/latest, /api/history, /api/history.csv and /api/energy. History accepts Unix second from and to query parameters and a bucket size in seconds. /api/energy covers at most 27 hours per request. Daily totals in this build are estimates from observed power. They skip gaps over 60 seconds and report coverage. Days in the UI use the browser time zone. Storage keeps roughly 30 days of raw readings and derives chart averages on read. Inverter counters and longer-term roll-ups remain in the [PRD](PRD.md).

## Add-on compatibility

Homehub's planned import workflow starts from a Home Assistant app's source at a pinned commit. The importer will inspect its manifest, startup scripts, dependencies and licences. A reviewed recipe will map the workload to a Unix process, using an upstream executable or the original language runtime where possible. Image metadata can help identify how a package starts. Recreating its behaviour in Rust or Go takes a separate port. Home Assistant Core integrations, including HACS integrations such as Solarman, need an adapter for the features Homehub wants to use. [Home Assistant apps and integrations](https://www.home-assistant.io/docs/apps-and-integrations/) · [Native import design and candidate tests](PRD.md#native-add-on-import)

Today the native launcher takes a locally authored recipe and runs an existing executable as the current user. The official Example 1.3.1 manifest passed a native smoke test using a small local adapter. Source inspection and managed Linux services are planned. See [Use a native replacement](#use-a-native-replacement) for the current commands.

### Generate a Compose project

Pass config.yaml, config.yml or config.json, or the directory containing one manifest. To use an online repository, check it out locally and point the converter at the app folder. Run from the repository root following the demo build above.

~~~sh
./target/release/homehub addon convert /path/to/app
./target/release/homehub addon convert /path/to/app --output .homehub/imported
docker compose -f .homehub/imported/compose.yaml config --quiet
docker compose -f .homehub/imported/compose.yaml up -d
docker compose -f .homehub/imported/compose.yaml logs
docker compose -f .homehub/imported/compose.yaml down
~~~

The preview includes the image, architecture, port bindings, private mounts, option names and blockers. Use --options to supply local YAML or JSON overrides and --digest to pin a digest you have verified. A container starts with network disabled unless you choose --network or publish a declared port such as --publish 9541/tcp. Published ports use loopback. The project gets a private /data volume directory and an options.json with restricted file permissions. Basic app_config, share and ssl mappings use dedicated directories under that project.

Only make projects from trusted images. Manifest checks identify declared incompatibilities, including Supervisor dependencies, host privileges, custom mounts and source-only builds. Some images call Supervisor inside their entrypoint without declaring it. The generated project is a candidate until the actual image starts and exercises the required feature. [Home Assistant app runtime](https://contributors.home-assistant.io/apps/how-apps-work/)

### Add-ons that read options through Supervisor

Build the Rust options service once per Homehub version and architecture. Use `--supervisor-options` for a trusted image known to call Bashio for configuration. The generated project shares a unique token with the add-on and gives the compatibility service read-only access to that installation's options. The service exposes the authenticated options route and the Supervisor readiness endpoint on an internal network with no host port. The manifest checks still block broader Supervisor and host dependencies. [Supervisor API](https://contributors.home-assistant.io/apps/supervisor-api/)

~~~sh
docker build -t homehub-supervisor-options:0.2.0 .
mkdir -p .homehub
curl -fsSL https://raw.githubusercontent.com/hassio-addons/repository/42cf9cba271a426523528483cc32255225f55bb8/tasmoadmin/config.yaml -o .homehub/tasmoadmin.yaml
printf 'ssl: false\n' > .homehub/tasmoadmin-options.yaml
./target/release/homehub addon convert .homehub/tasmoadmin.yaml \
  --supervisor-options --options .homehub/tasmoadmin-options.yaml \
  --digest sha256:b6617fb7b2f46d7d8088b41487838f2652fb7f9fcd776e106eb8aea074270152 \
  --publish 9541/tcp --output .homehub/tasmoadmin
docker compose -f .homehub/tasmoadmin/compose.yaml up -d
~~~

Open `http://127.0.0.1:9541` for TasmoAdmin. The example disables TLS for the loopback port. Keep `.homehub/tasmoadmin/data` through container recreation. If you change the resolved options file, recreate both Compose services after validating your settings. Compose logs are the first place to check for additional runtime calls. Host actions, Home Assistant Core, ingress and service discovery still need their own implementations.

## Use a native replacement

Create a local JSON recipe with the manifest's slug and exact version, an absolute executable path, and the arguments to pass. For example:

~~~json
{
  "replaces": "example",
  "version": "1.3.1",
  "executable": "/usr/local/bin/my-rust-adapter",
  "args": []
}
~~~

~~~sh
./target/release/homehub addon convert /path/to/app --native ./native-recipe.json --output .homehub/native
./target/release/homehub addon run-native .homehub/native
~~~

The executable receives HOMEHUB_OPTIONS and HOMEHUB_DATA. It owns the interpretation of the exported options and runs as the current Unix account. Select a trusted native executable or supervise it under a dedicated systemd user. For a telemetry adapter that speaks version 1, pipe its JSON-line output to ingest. Existing upstream binaries can be used in the same way as a small Rust port.

## Checks

~~~sh
cargo fmt --check
cargo test --locked
node --check src/dashboard.js
~~~

## Licence

Homehub's own code is available under the [MIT licence](LICENSE). Home Assistant and many third-party apps and integrations publish open-source code. Check each upstream licence before copying, adapting or redistributing anything. The add-on wrapper, its workload and its dependencies can carry different terms. Imported software keeps its upstream licences. Homehub is independent of Home Assistant. [Home Assistant Example licence](https://github.com/home-assistant/apps-example/blob/78c6864328ad291730785b07a9979d2540676c44/LICENSE) · [TasmoAdmin licence](https://github.com/TasmoAdmin/TasmoAdmin/blob/v5.0.0/LICENSE)
