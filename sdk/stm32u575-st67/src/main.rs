//! Kestrel on the NUCLEO-U575ZI-Q with the X-NUCLEO-67W61M1 (ST67W611M1)
//! Wi-Fi expansion board: SPI to the module, DHCP, TLS, MQTT.
//!
//! The module must run ST's **T02** mission firmware (raw Ethernet frames;
//! TCP/IP runs on the STM32). Pins are those of ST's X-CUBE-ST67W61 project
//! for this board.
#![no_std]
#![no_main]

use core::fmt::Arguments;
use core::sync::atomic::{AtomicBool, Ordering};

use defmt::{error, info, unwrap, warn};
use defmt_rtt as _;
use embassy_executor::Spawner;
use embassy_net::tcp::TcpSocket;
use embassy_net::wire::IpAddr;
use embassy_net::{Stack, StackStorage, StaticPool};
use embassy_stm32::bind_interrupts;
use embassy_stm32::exti::{self, ExtiInput};
use embassy_stm32::gpio::{Level, Output, Pull, Speed};
use embassy_stm32::peripherals::{EXTI13, RNG};
use embassy_stm32::rng::{self, Rng};
use embassy_stm32::spi::{self, Spi};
use embassy_stm32::time::Hertz;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Timer};
use kestrel_sdk::kestrel_client::Client;
use kestrel_sdk::{Backoff, Buffers, Demo, SdkRng, config, session};
use panic_probe as _;
use st67w611::net::xarxa::{self, Control, HardwareAddress, State, WifiDevice};
use st67w611::types::WiFiMode;
use st67w611::wifi::WiFi;
use static_cell::{ConstStaticCell, StaticCell};

#[global_allocator]
static HEAP: emballoc::Allocator<{ 48 * 1024 }> = emballoc::Allocator::new();

bind_interrupts!(struct Irqs {
    EXTI13 => exti::InterruptHandler<EXTI13>;
    RNG => rng::InterruptHandler<RNG>;
});

/// Ethernet frames queued between the module and the TCP/IP stack.
const QUEUE: usize = 4;
static POOL: StaticPool<1514, 16> = StaticPool::new();

type SpiBus = AsyncSpi<Spi<'static, embassy_stm32::mode::Blocking, spi::mode::Master>>;

#[embassy_executor::task]
async fn wifi_task(runner: xarxa::Runner<'static, SpiBus, Output<'static>, QUEUE, QUEUE>) {
    runner.run().await;
}

#[embassy_executor::task]
async fn net_task(mut runner: embassy_net::Runner<'static>) {
    runner.run().await;
}

fn log(line: Arguments<'_>) {
    info!("{}", defmt::Display2Format(&line));
}

/// 160 MHz from the internal 16 MHz oscillator; HSI48 feeds the RNG.
fn clocks() -> embassy_stm32::Config {
    let mut config = embassy_stm32::Config::default();
    use embassy_stm32::rcc::*;
    config.rcc.hsi = true;
    config.rcc.hsi48 = Some(Default::default());
    config.rcc.pll1 = Some(Pll {
        source: PllSource::Hsi,
        prediv: PllPreDiv::Div1,
        mul: PllMul::Mul10,
        divp: None,
        fracn: Some(0),
        divq: None,
        divr: Some(PllDiv::Div1),
    });
    config.rcc.sys = Sysclk::Pll1R;
    config.rcc.voltage_range = VoltageScale::Range1;
    config
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let p = embassy_stm32::init(clocks());

    // Reset the module: CHIP_EN low, then high. BOOT low = run its firmware.
    let _boot = Output::new(p.PE9, Level::Low, Speed::Low);
    let mut enable = Output::new(p.PE11, Level::Low, Speed::Low);
    Timer::after_millis(100).await;
    enable.set_high();
    Timer::after_millis(500).await;

    let cs = Output::new(p.PD14, Level::Low, Speed::VeryHigh);
    let mut spi_config = spi::Config::default();
    spi_config.frequency = Hertz(20_000_000);
    // SPI1: SCK PA5, MOSI PA7, MISO PA6 (Arduino D13, D11, D12).
    let spi = AsyncSpi(Spi::new_blocking(p.SPI1, p.PA5, p.PA7, p.PA6, spi_config));

    let rdy = ExtiInput::new_async(p.PE13, p.EXTI13, Pull::None, Irqs);
    static READY: StaticCell<Signal<CriticalSectionRawMutex, ()>> = StaticCell::new();
    static HEADER_ACK: StaticCell<Signal<CriticalSectionRawMutex, ()>> = StaticCell::new();
    static LEVEL: ConstStaticCell<AtomicBool> = ConstStaticCell::new(AtomicBool::new(false));
    let ready = READY.init(Signal::new());
    let header_ack = HEADER_ACK.init(Signal::new());
    let level = LEVEL.take();
    spawner.spawn(unwrap!(rdy_task(rdy, ready, header_ack, level)));

    static WIFI: StaticCell<State<QUEUE, QUEUE>> = StaticCell::new();
    static CONTROL: StaticCell<Control<'static>> = StaticCell::new();
    // Placeholder MAC address, replaced by the module's own below.
    let (device, runner, mut control) = xarxa::new(
        spi,
        cs,
        ready,
        header_ack,
        level,
        WIFI.init(State::new()),
        [0x02, 0, 0, 0, 0, 1],
    );
    spawner.spawn(unwrap!(wifi_task(runner)));
    control.set_timeout(Duration::from_secs(30));
    let control: &'static Control<'static> = CONTROL.init(control);

    let mut rng = Rng::new(p.RNG, Irqs);
    let mut seed = [0; 8];
    unwrap!(rng.fill_bytes(&mut seed).await);

    let stack = join(spawner, control, device, u64::from_le_bytes(seed)).await;

    let Some(broker) = config::broker() else {
        defmt::panic!("KESTREL_BROKER must be IPv4:port");
    };
    let [a, b, c, d] = broker.ip().octets();
    let address = (IpAddr::v4(a, b, c, d), broker.port());

    static RX: ConstStaticCell<[u8; 4096]> = ConstStaticCell::new([0; 4096]);
    static TX: ConstStaticCell<[u8; 4096]> = ConstStaticCell::new([0; 4096]);
    static TLS: ConstStaticCell<Buffers> = ConstStaticCell::new(Buffers::new());
    let (rx, tx, buffers) = (RX.take(), TX.take(), TLS.take());

    let mut tls_rng = SdkRng(|bytes: &mut [u8]| rng.blocking_fill_bytes(bytes));
    let mut client = Client::new(config::options());
    let mut app = Demo::new(log);
    let mut backoff = Backoff::default();
    loop {
        match TcpSocket::new(stack, &mut rx[..], &mut tx[..]) {
            Ok(mut socket) => {
                socket.set_timeout(Some(Duration::from_secs(60)));
                match socket.connect(address).await {
                    Ok(()) => {
                        let (reader, writer) = socket.split();
                        let ended =
                            session(reader, writer, &mut tls_rng, &mut client, buffers, &mut app)
                                .await;
                        if let Err(err) = ended {
                            app.log(format_args!("connection ended: {err}"));
                        }
                    }
                    Err(err) => warn!("TCP connect failed: {}", err),
                }
                socket.abort();
            }
            Err(_) => error!("no free socket"),
        }
        if app.take_connected() {
            backoff.reset();
        }
        Timer::after(backoff.next_delay()).await;
    }
}

/// Starts the TCP/IP stack, joins the access point and waits for DHCP.
/// Loops until it works (the reason is logged each time).
async fn join(
    spawner: Spawner,
    control: &'static Control<'static>,
    device: WifiDevice<'static>,
    seed: u64,
) -> Stack<'static> {
    while control.wait_ready(Duration::from_secs(20)).await.is_err() {
        error!("the ST67 module does not answer: check seating and firmware");
    }
    match control.at("AT+CWNETMODE?").await {
        Ok(out) if out.lines.iter().any(|l| l.as_str() == "+CWNETMODE:0") => {}
        _ => error!("the module does not report the T02 firmware profile: flash ST's mission_t02"),
    }
    let mac = loop {
        match control.station_mac().await {
            Ok(mac) => break mac,
            Err(err) => error!("cannot read the MAC address: {}", err),
        }
        Timer::after_secs(5).await;
    };
    control.set_hardware_address(HardwareAddress::Ethernet(mac));

    static STORAGE: StaticCell<StackStorage<'static>> = StaticCell::new();
    static DEVICE: StaticCell<WifiDevice<'static>> = StaticCell::new();
    let (stack, runner) = Stack::new(STORAGE.init(StackStorage::new()), &POOL, seed);
    spawner.spawn(unwrap!(net_task(runner)));
    let iface = unwrap!(stack.add_iface_borrowed(DEVICE.init(device)));
    unwrap!(iface.set_dhcpv4(Some(Default::default())));

    let wifi = WiFi::new(control);
    if let Err(err) = wifi.set_mode(WiFiMode::Station).await {
        warn!("station mode: {}", err);
    }
    while let Err(err) = control
        .connect(config::WIFI_SSID, config::WIFI_PASSWORD)
        .await
    {
        warn!("Wi-Fi join failed: {}", err);
        Timer::after_secs(5).await;
    }
    info!("Wi-Fi joined, waiting for DHCP...");
    while !iface.is_config_v4_up() {
        Timer::after_millis(500).await;
    }
    stack
}

/// The blocking SPI bus behind the async trait the driver wants (no DMA:
/// simple, at the price of blocking during transfers).
struct AsyncSpi<S>(S);

impl<S: embedded_hal::spi::SpiBus> embedded_hal_async::spi::ErrorType for AsyncSpi<S> {
    type Error = S::Error;
}

impl<S: embedded_hal::spi::SpiBus> embedded_hal_async::spi::SpiBus for AsyncSpi<S> {
    async fn read(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        self.0.read(words)
    }
    async fn write(&mut self, words: &[u8]) -> Result<(), Self::Error> {
        self.0.write(words)
    }
    async fn transfer(&mut self, read: &mut [u8], write: &[u8]) -> Result<(), Self::Error> {
        self.0.transfer(read, write)
    }
    async fn transfer_in_place(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        self.0.transfer_in_place(words)
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        self.0.flush()
    }
}

/// Watches the module's RDY line and turns its edges into the driver's two
/// signals (rising: ready for a transfer; falling: header received). Polled
/// every 200 µs, as in the driver's own example.
#[embassy_executor::task]
async fn rdy_task(
    rdy: ExtiInput<'static, embassy_stm32::mode::Async>,
    ready: &'static Signal<CriticalSectionRawMutex, ()>,
    header_ack: &'static Signal<CriticalSectionRawMutex, ()>,
    level: &'static AtomicBool,
) {
    let mut last = rdy.is_high();
    level.store(last, Ordering::Relaxed);
    if last {
        ready.signal(());
    }
    loop {
        Timer::after_micros(200).await;
        let high = rdy.is_high();
        if high != last {
            last = high;
            level.store(high, Ordering::Relaxed);
            if high {
                ready.signal(());
            } else {
                header_ack.signal(());
            }
        }
    }
}
