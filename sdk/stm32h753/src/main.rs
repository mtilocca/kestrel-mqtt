//! Kestrel on the NUCLEO-H753ZI: Ethernet (LAN8742A, RMII), DHCP, TLS, MQTT.
//!
//! Build with the settings in `sdk/README.md`, e.g.
//! `KESTREL_BROKER=192.168.1.10:8883 KESTREL_CA_FILE=ca.pem cargo run --release`.
#![no_std]
#![no_main]

use core::fmt::Arguments;

use defmt::{info, unwrap, warn};
use defmt_rtt as _;
use embassy_executor::Spawner;
use embassy_net::StackResources;
use embassy_net::tcp::TcpSocket;
use embassy_stm32::bind_interrupts;
use embassy_stm32::eth::{self, Ethernet, GenericPhy, PacketQueue, Sma};
use embassy_stm32::peripherals::{ETH, ETH_SMA, RNG};
use embassy_stm32::rng::{self, Rng};
use embassy_time::{Duration, Timer};
use kestrel_sdk::kestrel_client::Client;
use kestrel_sdk::{Backoff, Buffers, Demo, config, session};
use panic_probe as _;
use static_cell::{ConstStaticCell, StaticCell};

/// The heap for the MQTT client's packets and queues.
#[global_allocator]
static HEAP: emballoc::Allocator<{ 48 * 1024 }> = emballoc::Allocator::new();

bind_interrupts!(struct Irqs {
    ETH => eth::InterruptHandler;
    HASH_RNG => rng::InterruptHandler<RNG>;
});

type Device = Ethernet<'static, ETH, GenericPhy<Sma<'static, ETH_SMA>>>;

#[embassy_executor::task]
async fn net_task(mut runner: embassy_net::Runner<'static, Device>) -> ! {
    runner.run().await
}

fn log(line: Arguments<'_>) {
    info!("{}", defmt::Display2Format(&line));
}

/// 400 MHz from the internal oscillator; HSI48 feeds the random generator.
fn clocks() -> embassy_stm32::Config {
    // (`rcc` has its own type named `Config`, hence the full path below.)
    let mut config = embassy_stm32::Config::default();
    use embassy_stm32::rcc::*;
    config.rcc.hsi = Some(HSIPrescaler::DIV1);
    config.rcc.hsi48 = Some(Default::default());
    config.rcc.pll1 = Some(Pll {
        source: PllSource::HSI,
        prediv: PllPreDiv::DIV4,
        mul: PllMul::MUL50,
        divp: Some(PllDiv::DIV2),
        divq: None,
        divr: None,
    });
    config.rcc.sys = Sysclk::PLL1_P;
    config.rcc.ahb_pre = AHBPrescaler::DIV2;
    config.rcc.apb1_pre = APBPrescaler::DIV2;
    config.rcc.apb2_pre = APBPrescaler::DIV2;
    config.rcc.apb3_pre = APBPrescaler::DIV2;
    config.rcc.apb4_pre = APBPrescaler::DIV2;
    config.rcc.voltage_scale = VoltageScale::Scale1;
    config
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let p = embassy_stm32::init(clocks());

    // A locally administered MAC address from the chip's unique id.
    let uid = embassy_stm32::uid::uid();
    let mac = [0x02, uid[0], uid[1], uid[4], uid[5], uid[8]];

    static PACKETS: StaticCell<PacketQueue<4, 4>> = StaticCell::new();
    // NUCLEO-H753ZI wiring of the RMII pins (UM2407).
    let device = Ethernet::new(
        PACKETS.init(PacketQueue::new()),
        p.ETH,
        Irqs,
        p.PA1,  // REF_CLK
        p.PA7,  // CRS_DV
        p.PC4,  // RXD0
        p.PC5,  // RXD1
        p.PG13, // TXD0
        p.PB13, // TXD1
        p.PG11, // TX_EN
        mac,
        p.ETH_SMA,
        p.PA2, // MDIO
        p.PC1, // MDC
    );

    let mut rng = Rng::new(p.RNG, Irqs);
    let mut seed = [0; 8];
    unwrap!(rng.async_fill_bytes(&mut seed).await);

    static RESOURCES: StaticCell<StackResources<3>> = StaticCell::new();
    let (stack, runner) = embassy_net::new(
        device,
        embassy_net::Config::dhcpv4(Default::default()),
        RESOURCES.init(StackResources::new()),
        u64::from_le_bytes(seed),
    );
    spawner.spawn(unwrap!(net_task(runner)));

    info!("waiting for the network (DHCP)...");
    stack.wait_config_up().await;
    if let Some(ip) = stack.config_v4() {
        info!("IP address {}", defmt::Display2Format(&ip.address));
    }
    let Some(broker) = config::broker() else {
        defmt::panic!("KESTREL_BROKER must be IPv4:port");
    };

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
            Err(err) => warn!("TCP connect failed: {}", err),
        }
        socket.abort();
        if app.take_connected() {
            backoff.reset();
        }
        Timer::after(backoff.next_delay()).await;
    }
}
