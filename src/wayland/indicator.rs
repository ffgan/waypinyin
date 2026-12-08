use futures_util::StreamExt;
use tokio::sync::watch;
use zbus::{interface, object_server::SignalEmitter, Connection, Proxy};

const PATH: &str = "/StatusNotifierItem";

struct Indicator {
    chinese: bool,
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl Indicator {
    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &str {
        "waypinyin"
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "Active"
    }

    #[zbus(property)]
    fn title(&self) -> &str {
        if self.chinese {
            "Waypinyin · 中文"
        } else {
            "Waypinyin · English"
        }
    }

    #[zbus(property)]
    fn icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        let mask = if self.chinese {
            [
                ".....##.....",
                ".....##.....",
                "############",
                "##...##...##",
                "##...##...##",
                "##...##...##",
                "##...##...##",
                "############",
                ".....##.....",
                ".....##.....",
                ".....##.....",
                ".....##.....",
            ]
        } else {
            [
                "............",
                "#####.#....#",
                "#.....##...#",
                "#.....##...#",
                "#.....#.#..#",
                "####..#.#..#",
                "#.....#..#.#",
                "#.....#..#.#",
                "#.....#...##",
                "#.....#...##",
                "#####.#....#",
                "............",
            ]
        };
        let color = if self.chinese {
            [95, 55, 20]
        } else {
            [40, 48, 62]
        };
        let mut pixels = Vec::with_capacity(24 * 24 * 4);
        for y in 0..24 {
            for x in 0..24 {
                let pixel = if (6..18).contains(&x)
                    && (6..18).contains(&y)
                    && mask[y - 6].as_bytes()[x - 6] == b'#'
                {
                    [255, 255, 255, 255]
                } else {
                    [255, color[0], color[1], color[2]]
                };
                pixels.extend(pixel);
            }
        }
        vec![(24, 24, pixels)]
    }

    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_title(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

pub(super) async fn run(updates: watch::Receiver<bool>) {
    if let Err(error) = publish(updates).await {
        eprintln!("waypinyin: status indicator: {error}");
    }
}

async fn publish(mut updates: watch::Receiver<bool>) -> zbus::Result<()> {
    let connection = Connection::session().await?;
    let chinese = *updates.borrow_and_update();
    connection
        .object_server()
        .at(PATH, Indicator { chinese })
        .await?;
    let item = connection
        .object_server()
        .interface::<_, Indicator>(PATH)
        .await?;
    let watcher: Proxy<'_> = zbus::proxy::Builder::new(&connection)
        .destination("org.kde.StatusNotifierWatcher")?
        .path("/StatusNotifierWatcher")?
        .interface("org.kde.StatusNotifierWatcher")?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    let mut owners = watcher.receive_owner_changed().await?;
    register(&watcher).await;

    loop {
        tokio::select! {
            result = updates.changed() => {
                if result.is_err() {
                    return Ok(());
                }
                let chinese = *updates.borrow_and_update();
                item.get_mut().await.chinese = chinese;
                Indicator::new_icon(item.signal_emitter()).await?;
                Indicator::new_title(item.signal_emitter()).await?;
            }
            owner = owners.next() => match owner {
                Some(Some(_)) => register(&watcher).await,
                Some(None) => {}
                None => return Ok(()),
            }
        }
    }
}

async fn register(watcher: &Proxy<'_>) {
    if let Err(error) = watcher
        .call::<_, _, ()>("RegisterStatusNotifierItem", &(PATH,))
        .await
    {
        if !matches!(
            &error,
            zbus::Error::MethodError(name, _, _)
                if name.as_str() == "org.freedesktop.DBus.Error.ServiceUnknown"
        ) {
            eprintln!("waypinyin: status indicator registration: {error}");
        }
    }
}
