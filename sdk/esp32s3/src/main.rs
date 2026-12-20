//! Kestrel on the ESP32-S3: Wi-Fi station, DHCP, TLS, MQTT.
#![no_std]
#![no_main]

use core::fmt::Arguments;

use embassy_executor::Spawner;
use embassy_net::StackResources;
use embassy_net::tcp::TcpSocket;
use embassy_time::{Duration, Timer};
use esp_backtrace as _;
use esp_hal::clock::CpuClock;
use esp_hal::rng::{Trng, TrngSource};
use esp_hal::timer::timg::TimerGroup;
use esp_println::println;
use esp_radio::wifi::sta::StationConfig;
use esp_radio::wifi::{AuthenticationMethodConfig, Config, Interface, WifiController};
use kestrel_sdk::kestrel_client::Client;
use kestrel_sdk::{Backoff, Buffers, Demo, config, session};
use static_cell::{ConstStaticCell, StaticCell};

// The application descriptor the ESP-IDF bootloader expects.
esp_bootloader_esp_idf::esp_app_desc!();

#[embassy_executor::task]
async fn net_task(mut runner: embassy_net::Runner<'static, Interface>) -> ! {
    runner.run().await
}

/// Keeps the station associated with the access point.
#[embassy_executor::task]
async fn wifi_task(mut controller: WifiController<'static>) -> ! {
    loop {
        match controller.connect_async().await {
            Ok(_) => {
                println!("Wi-Fi joined");
                if controller.wait_for_disconnect_async().await.is_err() {
                    println!("Wi-Fi: lost track of the connection");
                }
                println!("Wi-Fi disconnected");
            }
            Err(err) => println!("Wi-Fi join failed: {err:?}"),
        }
        Timer::after(Duration::from_secs(5)).await;
    }
}

fn log(line: Arguments<'_>) {
    println!("{line}");
}

#[esp_rtos::main]
async fn main(spawner: Spawner) {
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    // The heap (Wi-Fi driver and MQTT client).
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);
    esp_alloc::heap_allocator!(size: 48 * 1024);

    let timers = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timers.timer0);

    // The true random generator needs an entropy source (the ADC's noise).
    let _entropy = TrngSource::new(peripherals.RNG, peripherals.ADC1);
    let mut rng = Trng::try_new().expect("entropy source enabled above");

    let mut controller = WifiController::new(peripherals.WIFI, Default::default())
        .expect("Wi-Fi radio initialisation");
    let station = StationConfig::default()
        .with_ssid(
            config::WIFI_SSID
                .try_into()
                .expect("SSID: at most 32 bytes"),
        )
        .with_authentication(AuthenticationMethodConfig::Wpa2Personal(
            config::WIFI_PASSWORD
                .try_into()
                .expect("Wi-Fi password: at most 64 bytes"),
        ));
    controller
        .set_config(&Config::Station(station))
        .expect("Wi-Fi configuration");

    static RESOURCES: StaticCell<StackResources<3>> = StaticCell::new();
    let mut seed = [0; 8];
    rng.read(&mut seed);
    let (stack, runner) = embassy_net::new(
        Interface::station(),
        embassy_net::Config::dhcpv4(Default::default()),
        RESOURCES.init(StackResources::new()),
        u64::from_le_bytes(seed),
    );
    spawner.spawn(wifi_task(controller).expect("one Wi-Fi task"));
    spawner.spawn(net_task(runner).expect("one network task"));

    println!("waiting for the network (DHCP)...");
    stack.wait_config_up().await;
    if let Some(ip) = stack.config_v4() {
        println!("IP address {}", ip.address);
    }
    let broker = config::broker().expect("KESTREL_BROKER must be IPv4:port");

    static RX: ConstStaticCell<[u8; 4096]> = ConstStaticCell::new([0; 4096]);
    static TX: ConstStaticCell<[u8; 4096]> = ConstStaticCell::new([0; 4096]);
    static TLS: ConstStaticCell<Buffers> = ConstStaticCell::new(Buffers::new());
    let (rx, tx, buffers) = (RX.take(), TX.take(), TLS.take());

    // One client for the life of the program: it keeps the session state, so
    // a reconnect resumes where the last connection stopped.
    let mut client = Client::new(config::options());
    let mut app = Demo::new(log);
    let mut backoff = Backoff::default();
    loop {
        let mut socket = TcpSocket::new(stack, &mut rx[..], &mut tx[..]);
        // A dead link shows up as a timeout (longer than the keep-alive).
        socket.set_timeout(Some(Duration::from_secs(60)));
        match socket.connect(broker).await {
            Ok(()) => {
                let (reader, writer) = socket.split();
                let ended = session(reader, writer, &mut rng, &mut client, buffers, &mut app).await;
                if let Err(err) = ended {
                    app.log(format_args!("connection ended: {err}"));
                }
            }
            Err(err) => println!("TCP connect failed: {err:?}"),
        }
        socket.abort();
        if app.take_connected() {
            backoff.reset();
        }
        Timer::after(backoff.next_delay()).await;
    }
}
