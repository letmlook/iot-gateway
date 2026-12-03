//! Manager → 分区 broadcast → 有界汇聚队列 → 北向插件的完整消费链路。
//! 用回调握手堵住消费者，不靠 sleep 或调度速度制造 Lagged。
//! 直接向 Manager 的总线注入带序号的数据，排除南向轮询周期的影响。

use async_trait::async_trait;
use gateway_core::{Manager, Node};
use gateway_sdk::{
    DataValue, Group, GroupData, GroupId, GroupSubscription, NodeId, NodeKind, NorthPlugin,
    PluginConfig, PluginKind, PluginMeta, PluginResult, TagId,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(10);
const BURST: i32 = 256;

#[derive(Debug, PartialEq)]
enum Event {
    Entered(GroupId, i32),
    Delivered(GroupId, i32),
}

struct ControlledNorth {
    events: mpsc::UnboundedSender<Event>,
    gate: Mutex<Option<oneshot::Receiver<()>>>,
    active: AtomicUsize,
}

struct ActiveCall<'a>(&'a AtomicUsize);

impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ControlledNorth {
    fn block_next(&self) -> oneshot::Sender<()> {
        let (tx, rx) = oneshot::channel();
        assert!(self.gate.lock().unwrap().replace(rx).is_none());
        tx
    }
}

#[async_trait]
impl NorthPlugin for ControlledNorth {
    fn meta(&self) -> PluginMeta {
        PluginMeta {
            name: "controlled-north",
            kind: PluginKind::North,
            description: None,
            version: "0.0.0",
            name_zh: None,
            name_en: None,
            description_zh: None,
            description_en: None,
        }
    }

    async fn open(&self, _: NodeId, _: PluginConfig) -> PluginResult<()> {
        Ok(())
    }

    async fn close(&self, _: NodeId) -> PluginResult<()> {
        Ok(())
    }

    async fn set_subscriptions(&self, _: NodeId, _: &[GroupSubscription]) -> PluginResult<()> {
        Ok(())
    }

    async fn on_group_data(&self, _: NodeId, data: Arc<GroupData>) -> PluginResult<()> {
        let DataValue::Int32(seq) = data.values[0].1 else {
            panic!("测试消息必须携带序号");
        };
        self.active.fetch_add(1, Ordering::SeqCst);
        let _active = ActiveCall(&self.active);
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            self.events
                .send(Event::Entered(data.group_id, seq))
                .unwrap();
            gate.await.expect("测试应显式释放或由 Manager 取消回调");
        }
        self.events
            .send(Event::Delivered(data.group_id, seq))
            .unwrap();
        Ok(())
    }
}

struct Probe {
    id: NodeId,
    plugin: Arc<ControlledNorth>,
    events: mpsc::UnboundedReceiver<Event>,
}

impl Probe {
    async fn next(&mut self) -> Event {
        timeout(DEADLINE, self.events.recv())
            .await
            .expect("等待插件握手超时")
            .expect("插件事件通道关闭")
    }

    async fn delivered(&mut self, group: GroupId, seq: i32) {
        assert_eq!(self.next().await, Event::Delivered(group, seq));
    }

    fn assert_idle(&mut self) {
        assert_eq!(self.plugin.active.load(Ordering::SeqCst), 0);
        assert!(self.events.try_recv().is_err(), "不应有重复或过期投递");
    }
}

async fn add_north(manager: &mut Manager, name: &str) -> Probe {
    let (events, rx) = mpsc::unbounded_channel();
    let plugin = Arc::new(ControlledNorth {
        events,
        gate: Mutex::new(None),
        active: AtomicUsize::new(0),
    });
    manager.register_north(name, plugin.clone());
    let node = manager
        .node_create(
            name.into(),
            NodeKind::North,
            name.into(),
            PluginConfig::default(),
        )
        .await
        .unwrap();
    Probe {
        id: node.id(),
        plugin,
        events: rx,
    }
}

fn add_source(manager: &Manager) -> (NodeId, GroupId, GroupId) {
    let source = Node::new(
        "source",
        NodeKind::South,
        "injected",
        PluginConfig::default(),
    );
    let id = source.id();
    manager.store.node_insert(source);
    let a = Group::new("a", 1000);
    let b = Group::new("b", 1000);
    let ids = (id, a.id, b.id);
    manager.store.group_insert(id, a);
    manager.store.group_insert(id, b);
    ids
}

fn sub(south_node_id: NodeId, group_id: GroupId) -> GroupSubscription {
    GroupSubscription {
        south_node_id,
        group_id,
    }
}

fn publish(manager: &Manager, source: NodeId, group: GroupId, seq: i32) -> usize {
    manager
        .bus
        .publish(Arc::new(GroupData {
            node_id: source,
            group_id: group,
            ts: chrono::Utc::now(),
            values: vec![(TagId::new(), DataValue::Int32(seq))],
            node_name: None,
            group_name: None,
            tag_names: None,
        }))
        .unwrap_or_else(|_| panic!("消息 {seq} 没有接收器"))
}

async fn stop(manager: &Manager, id: NodeId) {
    timeout(DEADLINE, manager.node_stop(id))
        .await
        .expect("停止节点超时")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_plugins_lag_independently_and_recover_without_stalling_fast_groups() {
    let mut manager = Manager::with_bus_capacity(16);
    let (source, a, b) = add_source(&manager);
    let mut slow_a = add_north(&mut manager, "slow-a").await;
    let mut slow_b = add_north(&mut manager, "slow-b").await;
    let mut fast = add_north(&mut manager, "fast").await;
    let mut other = add_north(&mut manager, "other-group").await;
    for probe in [&slow_a, &slow_b, &fast, &other] {
        let group = if probe.id == other.id { b } else { a };
        manager
            .set_north_subscriptions(probe.id, vec![sub(source, group)])
            .await;
        manager.node_start(probe.id).await.unwrap();
    }
    let release_a = slow_a.plugin.block_next();
    let release_b = slow_b.plugin.block_next();
    assert_eq!(publish(&manager, source, a, 0), 3);
    assert_eq!(slow_a.next().await, Event::Entered(a, 0));
    assert_eq!(slow_b.next().await, Event::Entered(a, 0));
    fast.delivered(a, 0).await;

    // 回调已被握手确认阻塞。256 条远超每节点汇聚容量 64 + 转发中 1 + broadcast 16。
    // 每条都等快插件确认，保证慢节点丢包不是测试生产者饿死所有消费者造成的。
    for seq in 1..=BURST {
        assert_eq!(publish(&manager, source, a, seq), 3);
        fast.delivered(a, seq).await;
        assert_eq!(publish(&manager, source, b, seq), 1);
        other.delivered(b, seq).await;
    }
    assert_eq!(slow_a.plugin.active.load(Ordering::SeqCst), 1);
    assert_eq!(slow_b.plugin.active.load(Ordering::SeqCst), 1);
    release_a.send(()).unwrap();
    release_b.send(()).unwrap();

    let mut losses = HashMap::new();
    let mut delivered = 0;
    for probe in [&mut slow_a, &mut slow_b] {
        let mut sequences = Vec::new();
        loop {
            let Event::Delivered(group, seq) = probe.next().await else {
                panic!("释放后不应再次阻塞");
            };
            assert_eq!(group, a);
            sequences.push(seq);
            if seq == BURST {
                break;
            }
        }
        assert_eq!(sequences[0], 0);
        assert!(
            sequences.windows(2).all(|w| w[0] < w[1]),
            "不得重复或乱序转发"
        );
        let lost = (BURST + 1) as u64 - sequences.len() as u64;
        assert!(
            lost >= (BURST - 64 - 1 - 16) as u64,
            "两层有界缓冲必须实际溢出"
        );
        losses.insert(probe.id, lost);
        delivered += sequences.len() as u64;
    }

    // 已排空后再发哨兵，证明慢节点继续工作，且同组快节点仍只转发一次。
    publish(&manager, source, a, BURST + 1);
    for probe in [&mut slow_a, &mut slow_b, &mut fast] {
        probe.delivered(a, BURST + 1).await;
    }
    for probe in [&mut slow_a, &mut slow_b, &mut fast, &mut other] {
        stop(&manager, probe.id).await;
        probe.assert_idle();
    }
    let metrics = manager.data_flow_snapshot();
    assert_eq!(
        metrics
            .lagged_by_node
            .into_iter()
            .collect::<HashMap<_, _>>(),
        losses
    );
    assert_eq!(metrics.north_lagged, losses.values().sum::<u64>());
    let expected = delivered + (BURST + 1) as u64 + BURST as u64 + 3;
    assert_eq!(metrics.north_received, expected);
    assert_eq!(metrics.north_forwarded, expected);
    assert_eq!(metrics.north_on_group_data_ok, expected);
    assert_eq!(metrics.north_on_group_data_err, 0);
    assert_eq!(metrics.north_filtered, 0);
}

#[tokio::test]
async fn stopping_a_blocked_plugin_joins_consumers_before_restart() {
    let mut manager = Manager::with_bus_capacity(16);
    let (source, a, _) = add_source(&manager);
    let mut probe = add_north(&mut manager, "restart").await;
    manager
        .set_north_subscriptions(probe.id, vec![sub(source, a)])
        .await;
    manager.node_start(probe.id).await.unwrap();
    let release = probe.plugin.block_next();
    publish(&manager, source, a, 0);
    assert_eq!(probe.next().await, Event::Entered(a, 0));
    for seq in 1..=5 {
        publish(&manager, source, a, seq);
    }

    stop(&manager, probe.id).await;
    assert_eq!(
        probe.plugin.active.load(Ordering::SeqCst),
        0,
        "stop 返回时旧回调必须结束"
    );
    assert!(release.send(()).is_err(), "取消必须丢弃旧回调 future");
    assert_eq!(
        manager.bus.subscriber_count(),
        0,
        "空闲的分区转发任务也必须回收"
    );
    probe.assert_idle();

    for seq in 100..103 {
        manager.node_start(probe.id).await.unwrap();
        assert_eq!(publish(&manager, source, a, seq), 1);
        probe.delivered(a, seq).await;
        stop(&manager, probe.id).await;
        assert_eq!(manager.bus.subscriber_count(), 0);
        probe.assert_idle();
    }
    assert_eq!(manager.data_flow_snapshot().north_on_group_data_ok, 3);
}

#[tokio::test]
async fn replacing_subscriptions_cancels_old_backlog_and_deduplicates_delivery() {
    let mut manager = Manager::with_bus_capacity(16);
    let (source, a, b) = add_source(&manager);
    let mut probe = add_north(&mut manager, "resubscribe").await;
    manager
        .set_north_subscriptions(probe.id, vec![sub(source, a)])
        .await;
    manager.node_start(probe.id).await.unwrap();
    let release = probe.plugin.block_next();
    publish(&manager, source, a, 0);
    assert_eq!(probe.next().await, Event::Entered(a, 0));
    for seq in 1..=5 {
        publish(&manager, source, a, seq);
    }

    timeout(
        DEADLINE,
        manager.set_north_subscriptions(probe.id, vec![sub(source, b), sub(source, b)]),
    )
    .await
    .expect("替换订阅超时");
    assert_eq!(
        probe.plugin.active.load(Ordering::SeqCst),
        0,
        "替换订阅必须等待旧回调取消"
    );
    assert!(release.send(()).is_err());
    assert_eq!(manager.bus.subscriber_count(), 1);
    probe.assert_idle();

    // 运行中反复替换/重复启动：当前分区始终只有一个实际接收器。
    for (seq, group) in [(100, b), (101, a), (102, b)] {
        manager
            .set_north_subscriptions(probe.id, vec![sub(source, group), sub(source, group)])
            .await;
        manager.node_start(probe.id).await.unwrap();
        assert_eq!(manager.bus.subscriber_count(), 1);
        assert_eq!(publish(&manager, source, group, seq), 1);
        probe.delivered(group, seq).await;
    }
    manager.set_north_subscriptions(probe.id, vec![]).await;
    assert_eq!(manager.bus.subscriber_count(), 0);
    stop(&manager, probe.id).await;
    probe.assert_idle();
    assert_eq!(manager.data_flow_snapshot().north_on_group_data_ok, 3);
}
