use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::channel::mpsc::UnboundedSender;
use futures::stream::unfold;
use futures::StreamExt;
use log::{debug, error, info, trace, warn};
#[cfg(feature = "zenoh")]
use ros2_client::QosProfile;
use ros2_client::{Name, Node, NodeOptions};
#[cfg(feature = "dds")]
use ros2_client::{DEFAULT_PUBLISHER_QOS, DEFAULT_SUBSCRIPTION_QOS};

use arora_hal::{
    content_hash, target_keys, ComponentModel, Hal, HalAssets, HalDescription, HalError, HalResult,
    KeyDescriptions, UpdatesStream, DEVICE,
};
use arora_types::data::{Key, KeyMeta, State, StateChange};
use arora_types::value::{Type, Value};

use crate::config::{
    get_joint_ids_from_glb_file, JointIdMapping, ROS2RobotConfig, TopicConfig, TopicDirection,
    TopicMapping,
};
use crate::conversions::{
    message_to_state_change, ConvertingStateChangePublisher, FromStateChange, StateChangePublisher,
    ToStateChange,
};
use crate::msgs::{self, RosMessage};
use crate::ros2_error::ROS2RobotError;

/// Whether a config `message_type` string names the ROS message type `T`.
///
/// The configs store the short `package/Type` form; [`package_and_type`] resolves
/// both it and the REP-2016 `package/msg/Type` form back to `(package, type)`,
/// which we match against `T`'s compile-time identity — the typed replacement for
/// the old stringly-typed `MESSAGE_TYPE_STR` comparison.
///
/// [`package_and_type`]: arora_msgs_ros2::package_and_type
fn is_type<T: RosMessage>(message_type: &str) -> bool {
    arora_msgs_ros2::package_and_type(message_type) == Some((T::PACKAGE, T::TYPE_NAME))
}

/// A stream of state changes converted from the messages of one subscribed topic.
type StateChangeStream =
    std::pin::Pin<Box<dyn futures::Stream<Item = Result<StateChange, ROS2RobotError>> + Send>>;

/// A ROS2 robot as an [`arora_hal::Hal`], using native ros2_client for ROS2
/// communication.
///
/// The topology (topics, mappings, joint IDs) is fixed at construction from a
/// [`ROS2RobotConfig`]; the remaining state is interior-mutable so every trait
/// method takes `&self`.
///
/// `write()` awaits the DDS publishes directly; `try_send` hands the changes
/// to the queued-write task, which drives the same path — the caller never
/// waits on DDS discovery or publishing.
pub struct Ros2Hal {
    // The publish path and the state it drives, shared with the background tasks
    inner: Arc<Inner>,

    // Feeds the queued-write task
    outbound: UnboundedSender<StateChange>,

    // The robot's keys, from its configuration: fixed for the HAL's life
    keys: HashMap<Key, KeyMeta>,

    // Handles to abort background tasks when the HAL is dropped
    spinner_abort_handle: tokio::task::AbortHandle,
    subscriber_task_abort_handle: tokio::task::AbortHandle,
    send_task_abort_handle: tokio::task::AbortHandle,
}

/// The HAL internals behind both write entries: `write()` calls straight in,
/// the queued-write task serving `try_send` and the ROS-side subscriber task
/// hold their own handles.
struct Inner {
    // Inner ROS2 client node
    node: Node,

    // The robot's model, stated when the HAL is built: a device's models are
    // fixed for its life.
    model: Option<ComponentModel>,

    // Configuration
    config: ROS2RobotConfig,
    joint_ids_to_ros_names: HashMap<String, String>,

    // Observers registered through `updates()`; the ROS-side task feeds each one
    subscribers: Mutex<Vec<UnboundedSender<StateChange>>>,

    // Publishers that also convert StateChange to typed messages
    publishers: HashMap<String, Box<dyn StateChangePublisher>>,

    // Current state cache, shared with the ROS-side subscriber task
    current_state: Mutex<State>,
}

impl Ros2Hal {
    /// Create a new Ros2Hal with the given configuration.
    ///
    /// Iterates through the configured topics, sets up the appropriate
    /// publishers and/or subscribers, and starts a background task to process
    /// incoming state changes from subscribers. Must be called within a Tokio
    /// runtime that outlives the HAL (the ROS node spinner and the subscriber
    /// task run on it).
    pub async fn new(config: ROS2RobotConfig) -> Result<Self, ROS2RobotError> {
        config.validate()?;

        // Determine joint ID mappings
        let joint_ros_names_to_ids = match &config.joint_ids {
            JointIdMapping::FromGLB => {
                if let Some(ref glb_path) = config.model_glb_path {
                    get_joint_ids_from_glb_file(glb_path)?
                } else {
                    return Err(ROS2RobotError::ConfigError(
                        "JointIdMapping::FromGLB specified but no model_glb_path provided"
                            .to_string(),
                    ));
                }
            }
            JointIdMapping::Override(map) => map.clone(),
            JointIdMapping::Extend(map) => {
                let mut base_map = if let Some(ref glb_path) = config.model_glb_path {
                    get_joint_ids_from_glb_file(glb_path)?
                } else {
                    return Err(ROS2RobotError::ConfigError(
                        "JointIdMapping::Extend specified but no model_glb_path provided"
                            .to_string(),
                    ));
                };
                for (k, v) in map {
                    base_map.insert(k.clone(), v.clone());
                }
                base_map
            }
        };
        let keys = keys_of(&config, &joint_ros_names_to_ids);
        let joint_ids_to_ros_names = joint_ros_names_to_ids
            .iter()
            .map(|(ros_name, arora_id)| (arora_id.clone(), ros_name.clone()))
            .collect();

        let domain_id: u16 = config.domain_id.unwrap_or(0);
        info!("Connecting to ROS 2 domain {domain_id}");

        // Create ROS2 context and node
        let context_options = ros2_client::ContextOptions::new().domain_id(domain_id);
        let ctx = ros2_client::Context::with_options(context_options)
            .map_err(|e| ROS2RobotError::InitializationError(format!("{e:?}")))?;
        let node_name = ros2_client::NodeName::new("/", "arora")
            .map_err(|e| ROS2RobotError::ConfigError(format!("Invalid node name: {}", e)))?;
        // The DDS backend's `new_node` returns a `Result` and its `NodeOptions`
        // carries the rosout toggle; the Zenoh backend's is infallible and has
        // neither.
        #[cfg(feature = "dds")]
        let mut node = ctx
            .new_node(node_name, NodeOptions::new().enable_rosout(true))
            .map_err(|e| ROS2RobotError::InitializationError(format!("{e:?}")))?;
        #[cfg(feature = "zenoh")]
        let mut node = ctx.new_node(node_name, NodeOptions::new());

        // The DDS backend needs a background spinner so discovery, subscriptions
        // and publishers make progress (and `wait_for_subscription` can resolve);
        // the Zenoh backend drives them on its own async session, so there is
        // nothing to spin — a no-op task stands in to keep one abort handle and
        // one `Drop` path across both backends.
        #[cfg(feature = "dds")]
        let spinner_abort_handle = {
            let spinner = node
                .spinner()
                .map_err(|e| ROS2RobotError::InitializationError(format!("{e:?}")))?;
            tokio::spawn(spinner.spin()).abort_handle()
        };
        #[cfg(feature = "zenoh")]
        let spinner_abort_handle = tokio::spawn(async {}).abort_handle();

        let joint_ids = Arc::new(joint_ros_names_to_ids);
        let mut subscription_streams = Vec::new();
        let mut publishers: HashMap<String, Box<dyn StateChangePublisher>> = HashMap::new();

        // Set up mappings from config
        for topic_config in &config.topics {
            trace!("Processing topic config: {topic_config:?}");

            // Set up subscribers for input topics
            if matches!(
                topic_config.direction,
                TopicDirection::Subscribe | TopicDirection::Both
            ) {
                debug!("Configuring subscriber for topic: {}", topic_config.name);

                let stream =
                    Self::setup_subscriber(&mut node, topic_config.clone(), joint_ids.clone())
                        .await
                        .map_err(|e| ROS2RobotError::SubscriberError {
                            topic: topic_config.name.clone(),
                            reason: format!("{e:?}"),
                        })?;
                subscription_streams.push(stream);
            }

            // Set up publishers for output topics
            if matches!(
                topic_config.direction,
                TopicDirection::Publish | TopicDirection::Both
            ) {
                debug!("Configuring publisher for topic: {}", topic_config.name);
                // A topic of a type the HAL cannot publish yet is skipped, so
                // the rest of the robot still starts.
                match Self::setup_publisher(
                    &mut node,
                    &mut publishers,
                    &topic_config.name,
                    &topic_config.message_type,
                ) {
                    Err(ROS2RobotError::UnsupportedMessageType(msg_type)) => warn!(
                        "Skipping publisher for topic {}: {msg_type} is not supported",
                        topic_config.name
                    ),
                    result => result?,
                }
            }
        }

        let model = model_of(&config);
        let inner = Arc::new(Inner {
            node,
            model,
            config,
            joint_ids_to_ros_names,
            subscribers: Mutex::new(Vec::new()),
            publishers,
            current_state: Mutex::new(State::new()),
        });

        // Process state changes coming from the robot
        let task_inner = inner.clone();
        let subscriber_task_abort_handle = tokio::spawn(async move {
            debug!("State change processing task started.");

            let combined_subscription_stream =
                futures::stream::select_all(subscription_streams.iter_mut());
            tokio::pin!(combined_subscription_stream);

            loop {
                // Try to take next ROS message (already converted to StateChange)
                let res = combined_subscription_stream.next().await;

                match res {
                    Some(Ok(state_change)) => {
                        debug!("Received state change from subscriber: {:?}", state_change);
                        // Update current state
                        {
                            let mut current_state = task_inner
                                .current_state
                                .lock()
                                .expect("current state lock poisoned");
                            current_state.apply(state_change.clone());
                            debug!("State change processing task: Local state updated.");
                        }
                        // Notify observers, dropping the disconnected ones
                        {
                            let mut subscribers = task_inner
                                .subscribers
                                .lock()
                                .expect("subscribers lock poisoned");
                            subscribers
                                .retain(|tx| tx.unbounded_send(state_change.clone()).is_ok());
                            debug!("State change processing task: Observers notified.");
                        }
                    }
                    Some(Err(e)) => {
                        error!("Error from subscriber stream: {:?}", e);
                    }
                    None => {
                        warn!("Subscriber stream ended unexpectedly.");
                        break;
                    }
                }
            }

            debug!("State change processing task finished.");
        })
        .abort_handle();

        // The queued-write task: receives the changes `try_send` enqueues,
        // folds any backlog into one change (newest wins, per key and per target) so slow
        // publishes coalesce, and drives the same write path as `write()`.
        let (outbound, mut outbound_rx) = futures::channel::mpsc::unbounded::<StateChange>();
        let task_inner = inner.clone();
        let send_task_abort_handle = tokio::spawn(async move {
            while let Some(mut changes) = outbound_rx.next().await {
                while let Ok(later) = outbound_rx.try_recv() {
                    arora_hal::fold_newest_wins(&mut changes, later);
                }
                if let Err(e) = task_inner.write(changes).await {
                    warn!("Queued write failed: {e}");
                }
            }
        })
        .abort_handle();

        info!("Ros2Hal initialized successfully.");
        Ok(Self {
            inner,
            outbound,
            keys,
            spinner_abort_handle,
            subscriber_task_abort_handle,
            send_task_abort_handle,
        })
    }

    /// Dynamically dispatches to set up the correct type of subscriber based on the topic's message type.
    ///
    /// # Arguments
    ///
    /// * `topic` - The topic configuration for the subscriber.
    ///
    /// # Returns
    ///
    /// A stream of state changes, or a `ROS2RobotError` if setup fails or the message type is unsupported.
    async fn setup_subscriber(
        node: &mut Node,
        topic: TopicConfig,
        joint_ids: Arc<HashMap<String, String>>,
    ) -> Result<StateChangeStream, ROS2RobotError> {
        debug!("Setting up subscriber for topic: {}", topic.name);

        let message_type = topic.message_type.as_str();
        let state_change_stream = if is_type::<msgs::JointState>(message_type) {
            Self::setup_typed_subscriber::<msgs::JointState>(
                node,
                &topic.name,
                topic.mapping,
                joint_ids,
            )
        } else if is_type::<msgs::Float64MultiArray>(message_type) {
            Self::setup_typed_subscriber::<msgs::Float64MultiArray>(
                node,
                &topic.name,
                topic.mapping,
                joint_ids,
            )
        } else if is_type::<msgs::String>(message_type) {
            Self::setup_typed_subscriber::<msgs::String>(
                node,
                &topic.name,
                topic.mapping,
                joint_ids,
            )
        // Add more message types as needed
        } else {
            error!(
                "Unsupported message type for subscriber: {}",
                topic.message_type
            );
            return Err(ROS2RobotError::UnsupportedMessageType(
                topic.message_type.clone(),
            ));
        }?;

        info!("Successfully set up subscriber for topic: {}", topic.name);
        Ok(state_change_stream)
    }

    /// Sets up a type-specific subscriber for a given topic.
    ///
    /// Creates a subscriber on the node and wraps it into a stream that
    /// converts received messages into state changes.
    fn setup_typed_subscriber<
        T: RosMessage
            + ToStateChange
            + serde::de::DeserializeOwned
            + std::fmt::Debug
            + Send
            + Sync
            + 'static,
    >(
        node: &mut Node,
        topic_name: &str,
        topic_mapping: TopicMapping,
        joint_ids: Arc<HashMap<String, String>>,
    ) -> Result<StateChangeStream, ROS2RobotError> {
        debug!("Setting up typed subscriber for topic: {}", topic_name);

        let ros_topic_name = Name::parse(topic_name).map_err(|e| {
            ROS2RobotError::ConfigError(format!("Invalid topic name '{}': {}", topic_name, e))
        })?;

        let type_name = ros2_client::MessageTypeName::new(T::PACKAGE, T::TYPE_NAME);
        // The DDS backend's `create_topic` returns a `Result` and takes a
        // `QosPolicies`; the Zenoh backend's is infallible and takes a `QosProfile`.
        #[cfg(feature = "dds")]
        let topic = node
            .create_topic(&ros_topic_name, type_name, &DEFAULT_SUBSCRIPTION_QOS)
            .map_err(|e| ROS2RobotError::SubscriberError {
                topic: topic_name.to_owned(),
                reason: format!("{e:?}"),
            })?;
        #[cfg(feature = "zenoh")]
        let topic = node.create_topic(
            &ros_topic_name,
            type_name,
            &QosProfile::subscription_default(),
        );

        let subscription = node.create_subscription::<T>(&topic, None).map_err(|e| {
            ROS2RobotError::SubscriberError {
                topic: topic_name.to_owned(),
                reason: format!("{e:?}"),
            }
        })?;

        let topic_name = topic_name.to_owned();
        let stream = unfold(subscription, move |subscription| {
            let topic_name = topic_name.clone();
            let topic_mapping = topic_mapping.clone();
            let joint_ids = joint_ids.clone();
            async move {
                match subscription.async_take().await {
                    Ok((msg, _info)) => {
                        debug!("Received message on topic '{}': {:?}", topic_name, msg);
                        let state_change = message_to_state_change::<T>(
                            msg,
                            &topic_mapping,
                            &topic_name,
                            &joint_ids,
                        );
                        debug!(
                            "Converted message to state change for topic '{}': {:?}",
                            topic_name, state_change
                        );
                        Some((state_change, subscription))
                    }
                    Err(e) => Some((
                        Err(ROS2RobotError::SubscriberError {
                            topic: topic_name,
                            reason: format!("{e:?}"),
                        }),
                        subscription,
                    )),
                }
            }
        });

        Ok(stream.boxed())
    }

    /// Dynamically dispatches to set up the correct type of publisher based on the topic's message type.
    fn setup_publisher(
        node: &mut Node,
        publishers: &mut HashMap<String, Box<dyn StateChangePublisher>>,
        topic_name: &str,
        msg_type: &str,
    ) -> Result<(), ROS2RobotError> {
        debug!("Setting up publisher for topic: {}", topic_name);

        if is_type::<msgs::JointState>(msg_type) {
            Self::setup_typed_publisher::<msgs::JointState>(node, publishers, topic_name)?;
        } else if is_type::<msgs::Float64MultiArray>(msg_type) {
            Self::setup_typed_publisher::<msgs::Float64MultiArray>(node, publishers, topic_name)?;
        } else if is_type::<msgs::JointAnglesWithSpeed>(msg_type) {
            Self::setup_typed_publisher::<msgs::JointAnglesWithSpeed>(
                node, publishers, topic_name,
            )?;
        } else if is_type::<msgs::JointTrajectory>(msg_type) {
            Self::setup_typed_publisher::<msgs::JointTrajectory>(node, publishers, topic_name)?;
        } else if is_type::<msgs::String>(msg_type) {
            Self::setup_typed_publisher::<msgs::String>(node, publishers, topic_name)?;
        // Add more message types as needed
        } else {
            return Err(ROS2RobotError::UnsupportedMessageType(msg_type.to_owned()));
        }

        info!("Successfully set up publisher for topic: {}", topic_name);
        Ok(())
    }

    /// Sets up a type-specific publisher for a given topic.
    ///
    /// Creates a native ros2_client publisher wrapped in a converting publisher.
    fn setup_typed_publisher<
        T: RosMessage + FromStateChange + serde::Serialize + std::fmt::Debug + Send + Sync + 'static,
    >(
        node: &mut Node,
        publishers: &mut HashMap<String, Box<dyn StateChangePublisher>>,
        topic_name: &str,
    ) -> Result<(), ROS2RobotError> {
        debug!("Setting up typed publisher for topic: {}", topic_name);

        let ros_topic_name = Name::parse(topic_name).map_err(|e| {
            ROS2RobotError::ConfigError(format!("Invalid topic name '{}': {}", topic_name, e))
        })?;

        let type_name = ros2_client::MessageTypeName::new(T::PACKAGE, T::TYPE_NAME);
        // DDS: infallible-to-fallible `create_topic`/`create_publisher` on a
        // `QosPolicies`. Zenoh: infallible `create_topic` on a `QosProfile`, then
        // a publisher keyed with the message's real REP-2016 type hash so native
        // (C++) `rmw_zenoh` subscribers match it.
        #[cfg(feature = "dds")]
        let publisher = {
            let topic = node
                .create_topic(&ros_topic_name, type_name, &DEFAULT_PUBLISHER_QOS)
                .map_err(|e| ROS2RobotError::PublisherError {
                    topic: topic_name.to_owned(),
                    reason: format!("{e:?}"),
                })?;
            node.create_publisher::<T>(&topic, None).map_err(|e| {
                ROS2RobotError::PublisherError {
                    topic: topic_name.to_owned(),
                    reason: format!("{e:?}"),
                }
            })?
        };
        #[cfg(feature = "zenoh")]
        let publisher = {
            let topic =
                node.create_topic(&ros_topic_name, type_name, &QosProfile::publisher_default());
            let type_hash =
                arora_msgs_ros2::type_hash::<T>().map_err(|e| ROS2RobotError::PublisherError {
                    topic: topic_name.to_owned(),
                    reason: format!("{e:?}"),
                })?;
            node.create_publisher_with_type_hash::<T>(&topic, None, &type_hash)
                .map_err(|e| ROS2RobotError::PublisherError {
                    topic: topic_name.to_owned(),
                    reason: format!("{e:?}"),
                })?
        };

        let typed_publisher = ConvertingStateChangePublisher::new(publisher, topic_name.to_owned());

        debug!("Typed publisher created for topic: {}", topic_name);

        publishers.insert(topic_name.to_owned(), Box::new(typed_publisher));

        Ok(())
    }
}

impl Inner {
    /// The write path shared by [`Hal::write`] and the queued-write task.
    async fn write(&self, changes: StateChange) -> HalResult<()> {
        debug!(
            "Received write with state changes: {} set, {} unset",
            changes.set.len(),
            changes.unset.len()
        );

        let mut failures: Vec<String> = Vec::new();
        let mut published = 0usize;
        let mut matched = 0usize;

        for topic_config in &self.config.topics {
            // Skip topics not configured for publishing
            if !matches!(
                topic_config.direction,
                TopicDirection::Publish | TopicDirection::Both
            ) {
                continue;
            }

            let topic_name = &topic_config.name;
            let topic_mapping = &topic_config.mapping;

            // Skip if it is clear that this state change does not affect the topic
            if let TopicMapping::StandardMessage { field_mappings } = topic_mapping {
                if !field_mappings
                    .values()
                    .any(|v| changes.contains(&Key::from(v.clone())))
                {
                    continue;
                }
            }
            matched += 1;

            // Check if we have a publisher for this topic
            let Some(publisher) = self.publishers.get(topic_name) else {
                let msg = format!("No publisher found for topic: {topic_name}");
                error!("{msg}");
                failures.push(msg);
                continue;
            };
            debug!("Found publisher for topic '{}'", topic_name);

            // Publish using the trait-based publisher (handles conversion internally)
            publisher.wait_for_subscription(&self.node).await; // make sure it is ready first
            match publisher
                .publish_state_change(&changes, topic_mapping, &self.joint_ids_to_ros_names)
                .await
            {
                Ok(()) => {
                    debug!("Successfully published message to topic '{}'", topic_name);
                    published += 1;
                }
                Err(e) => {
                    let msg = format!("Failed to publish to topic '{topic_name}': {e}");
                    error!("{msg}");
                    failures.push(msg);
                }
            }
        }

        if matched == 0 {
            warn!("No suitable topic mapping found for state change");
        }

        // Update local state cache
        {
            let mut state = self.current_state.lock().expect("state lock poisoned");
            state.apply(changes);
        }

        if failures.is_empty() || published > 0 {
            for failure in &failures {
                warn!("Partial write failure: {failure}");
            }
            Ok(())
        } else {
            Err(HalError::Other(format!(
                "write failed on every matching topic: {}",
                failures.join("; ")
            )))
        }
    }
}

#[async_trait]
impl Hal for Ros2Hal {
    /// Describe the device from the robot configuration.
    async fn describe(&self) -> HalDescription {
        debug!("describe called.");
        description_of(&self.inner.config)
    }

    /// Retrieves the current values for the given keys from the local state
    /// cache. Absent keys read as `None`.
    async fn read(&self, keys: &[Key]) -> HalResult<Vec<Option<Value>>> {
        debug!("Received read request for {} keys", keys.len());
        let state = self
            .inner
            .current_state
            .lock()
            .expect("state lock poisoned");
        Ok(keys
            .iter()
            .map(|key| state.get(key).cloned().flatten())
            .collect())
    }

    /// Retrieves all key/value pairs currently held in the local state cache.
    async fn read_all(&self) -> HalResult<State> {
        debug!("Received read_all request");
        let state = self
            .inner
            .current_state
            .lock()
            .expect("state lock poisoned");
        debug!(
            "Returning all {} key-value pairs from local state",
            state.storage.len()
        );
        Ok(state.clone())
    }

    /// Applies actuator/state changes to the robot.
    ///
    /// Publishes target values to every matching ROS2 topic and updates the
    /// local state cache. Per-topic failures are logged as warnings; the call
    /// only errors when every matching topic failed to publish.
    async fn write(&self, changes: StateChange) -> HalResult<()> {
        self.inner.write(changes).await
    }

    /// Enqueues the changes onto the queued-write task and returns; the task
    /// folds the backlog (newest wins, per key and per target) and drives the same path as
    /// [`write`](Hal::write). Never waits on DDS discovery or publishing.
    fn try_send(&self, changes: &StateChange) {
        if changes.is_empty() {
            return;
        }
        if self.outbound.unbounded_send(changes.clone()).is_err() {
            warn!("Dropping a state change: the queued-write task is gone");
        }
    }

    /// The robot's keys, from its configuration ([`keys_of`]): one
    /// description, as they are fixed for the HAL's life.
    fn describe_keys(&self) -> KeyDescriptions {
        Box::pin(futures::stream::iter([self.keys.clone()]))
    }

    /// A feed of the changes the robot reports.
    ///
    /// Each feed immediately receives the current state as one `StateChange`
    /// (when non-empty), then every subsequent change.
    fn updates(&self) -> UpdatesStream {
        debug!("Received updates request");
        let (tx, rx) = futures::channel::mpsc::unbounded();

        let snapshot = self
            .inner
            .current_state
            .lock()
            .expect("state lock poisoned")
            .clone();
        if !snapshot.is_empty() {
            let _ = tx.unbounded_send(StateChange {
                set: snapshot.storage,
                unset: Default::default(),
            });
        }

        self.inner
            .subscribers
            .lock()
            .expect("subscribers lock poisoned")
            .push(tx);
        Box::pin(rx)
    }

    fn assets(&self) -> Option<&dyn HalAssets> {
        Some(self)
    }
}

/// The robot is one component, [`DEVICE`]; its model is the file at
/// `model_glb_path`, served only when the config says it may be.
impl HalAssets for Ros2Hal {
    fn models(&self) -> Vec<ComponentModel> {
        self.inner.model.iter().cloned().collect()
    }

    fn servable_glb(&self, component: &str) -> HalResult<Option<Vec<u8>>> {
        servable_glb_of(&self.inner.config, component)
    }
}

/// The keys of the robot `config` describes, whose joints `joint_ids` maps
/// from their ROS names to their Arora ids: what its topics read and write.
///
/// - A joint command topic (`JointState` or `Float64MultiArray` under a
///   joint-state mapping, `JointAnglesWithSpeed` under the joint-angles
///   mapping, `Float64MultiArray` under its own) reads, for each joint at the
///   root, `<joint>/target.position` and `<joint>.target_position`: `F64`
///   inputs.
/// - A `JointTrajectory` topic under the trajectory mapping reads
///   `common.target_trajectory`: a key-value input (`jointNames`, `points`).
/// - A `std_msgs/String` topic under a standard-message mapping carries its
///   text in `data`: published from the key `data` is mapped to, a `String`
///   input; received into that key (or `data`), a `String` output.
/// - A `JointState` topic received under a joint-state mapping reports each
///   joint's `<joint>.position`, `<joint>.velocity` and `<joint>.effort`; a
///   `Float64MultiArray` received under its own mapping, `<joint>.position`:
///   `F64` outputs.
///
/// Inputs are described for the joints whose Arora id is a name at the root
/// (no `.`, no `/`), the only joints the commands read; outputs for every
/// mapped joint, which is what a received message reports under its id. A
/// joint the robot reports under a ROS name the mapping lacks is not known in
/// advance, so not described. A key both read and reported is an input.
///
/// Not described either: a topic with a message type its mapping does not
/// convert, and a standard-message mapping of a type other than `String`,
/// whose keys are read or reported only alongside a mapped field.
fn keys_of(config: &ROS2RobotConfig, joint_ids: &HashMap<String, String>) -> HashMap<Key, KeyMeta> {
    let input = |ty| KeyMeta::new().editable().of_type(ty);
    let output = |ty| KeyMeta::new().of_type(ty);
    // Every mapped joint is reported under its id; a command names only the
    // ones at the root.
    let reported_joints: BTreeSet<&str> = joint_ids
        .values()
        .map(String::as_str)
        .filter(|joint| !joint.is_empty())
        .collect();
    let commanded_joints: BTreeSet<&str> = reported_joints
        .iter()
        .copied()
        .filter(|joint| !joint.contains(['.', '/']))
        .collect();
    let mut inputs = HashMap::new();
    let mut outputs = HashMap::new();
    for topic in &config.topics {
        let publishes = matches!(
            topic.direction,
            TopicDirection::Publish | TopicDirection::Both
        );
        let subscribes = matches!(
            topic.direction,
            TopicDirection::Subscribe | TopicDirection::Both
        );
        let message = topic.message_type.as_str();
        let joint_state = is_type::<msgs::JointState>(message);
        let multi_array = is_type::<msgs::Float64MultiArray>(message);
        match &topic.mapping {
            TopicMapping::StandardMessage { field_mappings } => {
                if !is_type::<msgs::String>(message) {
                    continue;
                }
                let text = field_mappings.get("data");
                if let Some(key) = text.filter(|_| publishes) {
                    inputs.insert(Key::new(key.clone()), input(Type::String));
                }
                if subscribes {
                    let key = text.map_or("data", String::as_str);
                    outputs.insert(Key::new(key), output(Type::String));
                }
            }
            TopicMapping::JointTrajectory => {
                if publishes && is_type::<msgs::JointTrajectory>(message) {
                    inputs.insert(
                        Key::from("common.target_trajectory"),
                        input(Type::KeyValue).described(
                            "A joint trajectory: `jointNames` (strings) and `points` \
                             (`positions`, `timeFromStart`, optional `velocities`, \
                             `accelerations`, `effort`).",
                        ),
                    );
                }
            }
            mapping => {
                let commands = match mapping {
                    TopicMapping::JointState { .. } => joint_state || multi_array,
                    TopicMapping::JointAngles => is_type::<msgs::JointAnglesWithSpeed>(message),
                    TopicMapping::Float64MultiArray => multi_array,
                    _ => false,
                };
                if publishes && commands {
                    for joint in &commanded_joints {
                        for key in target_keys(joint, "position") {
                            inputs.insert(key, input(Type::F64));
                        }
                    }
                }
                let reported: &[&str] = match mapping {
                    TopicMapping::JointState { .. } if joint_state => {
                        &["position", "velocity", "effort"]
                    }
                    TopicMapping::Float64MultiArray if multi_array => &["position"],
                    _ => &[],
                };
                if subscribes {
                    for joint in &reported_joints {
                        for component in reported {
                            outputs.insert(
                                Key::new(format!("{joint}.{component}")),
                                output(Type::F64),
                            );
                        }
                    }
                }
            }
        }
    }
    outputs.extend(inputs);
    outputs
}

fn description_of(config: &ROS2RobotConfig) -> HalDescription {
    HalDescription {
        model_family: config.model_family.clone(),
        hardware_version: config.hardware_version.clone(),
        software_version: config.software_version.clone(),
    }
}

/// The robot's model as the config states it: the file at `model_glb_path`,
/// hashed now, servable as the config says. A file that cannot be read is
/// still stated, without a hash.
fn model_of(config: &ROS2RobotConfig) -> Option<ComponentModel> {
    let path = config.model_glb_path.as_ref()?;
    let content_hash = match std::fs::read(path) {
        Ok(glb) => Some(content_hash(&glb)),
        Err(e) => {
            warn!("cannot read the robot model {path}: {e}");
            None
        }
    };
    Some(ComponentModel {
        component: DEVICE.to_string(),
        description: Some(description_of(config)),
        reference: None,
        content_hash,
        servable: config.model_glb_servable,
        mount: None,
    })
}

/// The bytes of the robot's model, when the config makes it servable.
fn servable_glb_of(config: &ROS2RobotConfig, component: &str) -> HalResult<Option<Vec<u8>>> {
    if component != DEVICE || !config.model_glb_servable {
        return Ok(None);
    }
    let Some(glb_path) = &config.model_glb_path else {
        return Ok(None);
    };
    match std::fs::read(glb_path) {
        Ok(bytes) => {
            debug!("read GLB file: {} ({} bytes)", glb_path, bytes.len());
            Ok(Some(bytes))
        }
        Err(e) => {
            error!("Failed to read GLB file {}: {}", glb_path, e);
            Err(HalError::Other(
                if e.kind() == std::io::ErrorKind::NotFound {
                    crate::config::missing_model_message(glb_path)
                } else {
                    format!("Failed to read GLB file {glb_path}: {e}")
                },
            ))
        }
    }
}

// Implement Drop to ensure cleanup
impl Drop for Ros2Hal {
    fn drop(&mut self) {
        debug!("Dropping Ros2Hal, aborting background tasks");
        self.spinner_abort_handle.abort();
        self.subscriber_task_abort_handle.abort();
        self.send_task_abort_handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{configs::nao, JointStateConversion};
    #[cfg(feature = "dds")]
    use futures::FutureExt;

    /// A DDS domain id that is unique across the tests in this binary, for
    /// isolation. A plain random domain (the previous approach) collides when two
    /// concurrently-running tests happen to draw the same value, letting one
    /// test's messages leak into another's subscription. Instead, seed a single
    /// process-wide counter once with a random base — so parallel `cargo test`
    /// binaries and any locally-running ROS graph rarely overlap — then hand out
    /// strictly-increasing ids, so no two tests here ever share a domain.
    #[cfg(feature = "dds")]
    fn unique_test_domain() -> u16 {
        use std::sync::atomic::{AtomicU16, Ordering};
        use std::sync::OnceLock;
        static COUNTER: OnceLock<AtomicU16> = OnceLock::new();
        let counter = COUNTER.get_or_init(|| AtomicU16::new(rand::random_range(1..=200)));
        // Keep within ROS 2's usable domain-id range and never 0 (the default
        // graph a local ROS install would use).
        1 + (counter.fetch_add(1, Ordering::Relaxed) % 232)
    }

    /// Drain everything the feed has already buffered, without blocking.
    #[cfg(feature = "dds")]
    fn drain(feed: &mut UpdatesStream) -> Vec<StateChange> {
        let mut out = Vec::new();
        while let Some(Some(change)) = feed.next().now_or_never() {
            out.push(change);
        }
        out
    }

    fn config_with_model(path: Option<&str>, servable: bool) -> ROS2RobotConfig {
        ROS2RobotConfig {
            model_family: Some("nao".to_string()),
            model_glb_path: path.map(str::to_string),
            model_glb_servable: servable,
            ..Default::default()
        }
    }

    #[test]
    fn the_model_file_is_stated_and_served_only_when_servable() {
        let path = crate::test_fixture::fixture_glb_path();
        let glb = std::fs::read(&path).expect("the fixture GLB");

        let model = model_of(&config_with_model(Some(&path), false)).expect("a model");
        assert_eq!(model.component, DEVICE);
        assert_eq!(model.content_hash, Some(content_hash(&glb)));
        assert!(!model.servable, "a model file is not servable by default");
        assert_eq!(
            model.description.and_then(|d| d.model_family).as_deref(),
            Some("nao")
        );
        assert_eq!(
            servable_glb_of(&config_with_model(Some(&path), false), DEVICE).unwrap(),
            None
        );

        let servable = config_with_model(Some(&path), true);
        assert!(model_of(&servable).unwrap().servable);
        assert_eq!(servable_glb_of(&servable, DEVICE).unwrap(), Some(glb));
        assert_eq!(servable_glb_of(&servable, "arm").unwrap(), None);
    }

    #[test]
    fn no_model_path_states_no_model() {
        let config = config_with_model(None, true);
        assert!(model_of(&config).is_none());
        assert_eq!(servable_glb_of(&config, DEVICE).unwrap(), None);
    }

    #[test]
    fn a_missing_servable_model_file_names_both_remedies() {
        let config = config_with_model(Some("/no/such/dir/nao.glb"), true);
        let model = model_of(&config).expect("the model is stated");
        assert_eq!(model.content_hash, None);
        let err = servable_glb_of(&config, DEVICE)
            .expect_err("a missing model file is an error")
            .to_string();
        assert!(err.contains("/no/such/dir/nao.glb does not exist"), "{err}");
        assert!(err.contains("model_glb_path"), "{err}");
    }

    #[test]
    fn test_nao_config_has_model_path() {
        // The NAO config names the default model path. Nothing fills that path
        // at build time, so this test checks the path and does not read it.
        let config = nao::create_config();

        let path = config
            .model_glb_path
            .expect("NAO config should have a model_glb_path");
        assert_eq!(path, crate::default_model_path!("nao"));
        assert!(
            path.ends_with("/models/nao.glb"),
            "NAO config path should end with '/models/nao.glb', got: {path}"
        );
    }

    /// Creates a HAL, subscribes to its updates, publishes JointState
    /// messages from a separate node, and verifies the HAL reports them.
    #[tokio::test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "rustdds 0.11 (no unicast-peer or interface config) is reliable on Linux only: \
                  macOS loopback loses its multicast SPDP discovery, and on Windows a participant \
                  fails to open on an adapter with no usable address (os error 10049). Linux CI \
                  runs it; elsewhere, ensure a multicast-capable interface and use `--ignored`."
    )]
    // Builds a second DDS node with the DDS-only surface (spinner, `QosPolicies`);
    // the Zenoh backend's live path is exercised elsewhere.
    #[cfg(feature = "dds")]
    async fn test_hal_updates_with_fake_ros() {
        use crate::get_now;
        use ros2_client::{Name as RosName, NodeName as RosNodeName, DEFAULT_PUBLISHER_QOS};
        use std::time::Duration;

        // Use an isolated domain to avoid interacting with any locally-running ROS graph.
        let domain_id: u16 = unique_test_domain();

        // Create a minimal config similar to NAO but with our isolated domain
        let config = ROS2RobotConfig {
            domain_id: Some(domain_id),
            topics: vec![TopicConfig::new::<msgs::JointState>(
                "/joint_states",
                TopicDirection::Subscribe,
                TopicMapping::JointState {
                    conversion: JointStateConversion::Standard,
                },
            )],
            joint_ids: JointIdMapping::Override(HashMap::from([
                ("HeadYaw".to_string(), "head_yaw".to_string()),
                ("HeadPitch".to_string(), "head_pitch".to_string()),
            ])),
            ..Default::default()
        };

        let hal = match Ros2Hal::new(config).await {
            Ok(hal) => hal,
            Err(e) => {
                eprintln!("Skipping test - failed to create HAL: {e:?}");
                return;
            }
        };

        // Subscribe to updates: the state is empty, so nothing arrives yet
        let mut feed = hal.updates();
        assert!(
            drain(&mut feed).is_empty(),
            "No update expected while the state is empty"
        );

        // Create a separate publisher node to simulate external ROS traffic
        let context_options = ros2_client::ContextOptions::new().domain_id(domain_id);
        let pub_ctx = ros2_client::Context::with_options(context_options).unwrap();
        let pub_node_name = RosNodeName::new("/", &format!("fake_robot_publisher_{domain_id}"))
            .expect("valid node name");
        let mut pub_node = pub_ctx.new_node(pub_node_name, NodeOptions::new()).unwrap();
        tokio::spawn(pub_node.spinner().unwrap().spin());

        let topic_name = RosName::parse("/joint_states").expect("valid topic name");
        let pub_topic = pub_node
            .create_topic(
                &topic_name,
                ros2_client::MessageTypeName::new(
                    msgs::JointState::PACKAGE,
                    msgs::JointState::TYPE_NAME,
                ),
                &DEFAULT_PUBLISHER_QOS,
            )
            .expect("create publisher topic");
        let publisher = pub_node
            .create_publisher::<msgs::JointState>(&pub_topic, None)
            .expect("create publisher");
        tokio::time::timeout(
            Duration::from_secs(5),
            publisher.wait_for_subscription(&pub_node),
        )
        .await
        .expect(
            "DDS discovery timed out (5s): the external publisher never matched the \
             HAL's subscription. On macOS this is usually multicast SPDP \
             discovery failing on loopback — see test diagnostics.",
        );

        // Publish a JointState message (simulating robot publishing its state)
        let msg = msgs::JointState {
            header: msgs::Header {
                stamp: get_now(),
                frame_id: "base_link".to_string(),
            },
            name: vec!["HeadYaw".to_string(), "HeadPitch".to_string()],
            position: vec![0.5, -0.3],
            velocity: vec![0.1, 0.2],
            effort: vec![],
        };

        tokio::spawn(async move {
            loop {
                publisher
                    .async_publish(msg.clone())
                    .await
                    .expect("publish joint state");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });

        // Wait for the next state change: it should reflect the published joint states
        let state_change = feed.next().await.expect("feed closed unexpectedly");

        println!(
            "Received state change with {} keys: {:?}",
            state_change.set.len(),
            state_change.set.keys().collect::<Vec<_>>()
        );
        assert!(!state_change.is_empty(), "Expected non-empty state change");

        // Verify we received the expected state changes
        let head_yaw_pos = Key::from("head_yaw.position".to_string());
        let head_pitch_pos = Key::from("head_pitch.position".to_string());

        assert!(
            state_change.set.contains_key(&head_yaw_pos),
            "Expected head_yaw.position in state change, got keys: {:?}",
            state_change.set.keys().collect::<Vec<_>>()
        );
        assert!(
            state_change.set.contains_key(&head_pitch_pos),
            "Expected head_pitch.position in state change"
        );

        assert_eq!(
            state_change.set.get(&head_yaw_pos),
            Some(&Some(Value::from(0.5))),
            "head_yaw.position should be 0.5"
        );
        assert_eq!(
            state_change.set.get(&head_pitch_pos),
            Some(&Some(Value::from(-0.3))),
            "head_pitch.position should be -0.3"
        );

        println!("Successfully received state change: {:?}", state_change);
    }

    /// Creates a HAL with a Publish-direction topic, calls `write()` with a
    /// StateChange, and verifies an external subscriber receives the correctly
    /// converted ROS2 message.
    #[tokio::test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "rustdds 0.11 (no unicast-peer or interface config) is reliable on Linux only: \
                  macOS loopback loses its multicast SPDP discovery, and on Windows a participant \
                  fails to open on an adapter with no usable address (os error 10049). Linux CI \
                  runs it; elsewhere, ensure a multicast-capable interface and use `--ignored`."
    )]
    #[cfg(feature = "dds")]
    async fn test_hal_publish_via_write() {
        use ros2_client::{Name as RosName, NodeName as RosNodeName, DEFAULT_PUBLISHER_QOS};
        use std::time::Duration;

        // Use an isolated domain to avoid interacting with any locally-running ROS graph.
        let domain_id: u16 = unique_test_domain();

        // Create a config with a Publish-direction topic
        let config = ROS2RobotConfig {
            domain_id: Some(domain_id),
            topics: vec![TopicConfig::new::<msgs::JointState>(
                "/joint_commands",
                TopicDirection::Publish,
                TopicMapping::JointState {
                    conversion: JointStateConversion::Standard,
                },
            )],
            joint_ids: JointIdMapping::Override(HashMap::from([
                ("HeadYaw".to_string(), "head_yaw".to_string()),
                ("HeadPitch".to_string(), "head_pitch".to_string()),
            ])),
            ..Default::default()
        };

        let hal = Ros2Hal::new(config).await.expect("failed to create HAL");

        // Create a separate subscriber node to receive messages from the HAL
        let context_options = ros2_client::ContextOptions::new().domain_id(domain_id);
        let sub_ctx = ros2_client::Context::with_options(context_options)
            .expect("failed to create subscriber context");

        let sub_node_name = RosNodeName::new("/", &format!("test_subscriber_{domain_id}"))
            .expect("valid node name");
        let mut sub_node = sub_ctx
            .new_node(sub_node_name, NodeOptions::new())
            .expect("failed to create subscriber node");
        tokio::spawn(sub_node.spinner().unwrap().spin());

        let topic_name = RosName::parse("/joint_commands").expect("valid topic name");
        // Use DEFAULT_PUBLISHER_QOS for the subscriber topic to match the publisher's QoS
        // (particularly Reliability::Reliable vs BestEffort)
        let sub_topic = sub_node
            .create_topic(
                &topic_name,
                ros2_client::MessageTypeName::new(
                    msgs::JointState::PACKAGE,
                    msgs::JointState::TYPE_NAME,
                ),
                &DEFAULT_PUBLISHER_QOS,
            )
            .expect("create subscriber topic");
        let subscriber = sub_node
            .create_subscription::<msgs::JointState>(&sub_topic, None)
            .expect("create subscriber");

        // Give time for DDS discovery between subscriber and the HAL's publisher
        tokio::time::sleep(Duration::from_millis(500)).await;

        // Create a state change to publish
        // The joint command reads the position targets.
        let mut state_change = StateChange::new();
        state_change.set.insert(
            Key::from("head_yaw.target_position".to_string()),
            Some(Value::from(1.23)),
        );
        state_change.set.insert(
            Key::from("head_pitch.target_position".to_string()),
            Some(Value::from(-0.45)),
        );

        // Spawn a task to repeatedly publish via the HAL's write method
        let state_change_clone = state_change.clone();
        tokio::spawn(async move {
            loop {
                let _ = hal.write(state_change_clone.clone()).await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });

        // `async_take` waits for the next sample, so the timeout is what bounds
        // the wait; a read error is skipped like a missing sample.
        let msg = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match subscriber.async_take().await {
                    Ok((msg, _info)) => break msg,
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        })
        .await
        .expect("timeout waiting for JointState message");

        println!("Received JointState message: {:?}", msg);

        // Verify the message content
        // The conversion maps joint_id (head_yaw) back to ROS name (HeadYaw)
        assert!(
            msg.name.contains(&"HeadYaw".to_string()),
            "Message should contain HeadYaw joint, got: {:?}",
            msg.name
        );
        assert!(
            msg.name.contains(&"HeadPitch".to_string()),
            "Message should contain HeadPitch joint, got: {:?}",
            msg.name
        );

        // Find indices and check positions
        let head_yaw_idx = msg
            .name
            .iter()
            .position(|n| n == "HeadYaw")
            .expect("HeadYaw index");
        let head_pitch_idx = msg
            .name
            .iter()
            .position(|n| n == "HeadPitch")
            .expect("HeadPitch index");

        assert!(
            (msg.position[head_yaw_idx] - 1.23).abs() < 0.001,
            "HeadYaw position should be 1.23, got: {}",
            msg.position[head_yaw_idx]
        );
        assert!(
            (msg.position[head_pitch_idx] - (-0.45)).abs() < 0.001,
            "HeadPitch position should be -0.45, got: {}",
            msg.position[head_pitch_idx]
        );

        println!("Successfully published and received JointState: {:?}", msg);
    }

    /// Verifies the HAL subscribes to a String topic and converts the message
    /// to a StateChange visible through `updates()`.
    #[tokio::test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "rustdds 0.11 (no unicast-peer or interface config) is reliable on Linux only: \
                  macOS loopback loses its multicast SPDP discovery, and on Windows a participant \
                  fails to open on an adapter with no usable address (os error 10049). Linux CI \
                  runs it; elsewhere, ensure a multicast-capable interface and use `--ignored`."
    )]
    #[cfg(feature = "dds")]
    async fn test_hal_subscribe_string_topic() {
        use ros2_client::{Name as RosName, NodeName as RosNodeName, DEFAULT_PUBLISHER_QOS};
        use std::time::Duration;

        // Use an isolated domain to avoid interacting with any locally-running ROS graph.
        let domain_id: u16 = unique_test_domain();

        // Create a config with a Subscribe-direction String topic
        // field_mappings maps ROS field "data" to the Arora key "text"
        let config = ROS2RobotConfig {
            domain_id: Some(domain_id),
            topics: vec![TopicConfig::new::<msgs::String>(
                "/speech_status",
                TopicDirection::Subscribe,
                TopicMapping::StandardMessage {
                    field_mappings: {
                        let mut mappings = std::collections::HashMap::new();
                        mappings.insert("data".to_string(), "text".to_string());
                        mappings
                    },
                },
            )],
            joint_ids: JointIdMapping::Override(HashMap::new()),
            ..Default::default()
        };

        let hal = Ros2Hal::new(config).await.expect("failed to create HAL");

        // Subscribe to updates: the state is empty, so nothing arrives yet
        let mut feed = hal.updates();
        assert!(
            drain(&mut feed).is_empty(),
            "No update expected while the state is empty"
        );

        // Create a separate publisher node to simulate external ROS traffic
        let context_options = ros2_client::ContextOptions::new().domain_id(domain_id);
        let pub_ctx = ros2_client::Context::with_options(context_options)
            .expect("failed to create publisher context");

        let pub_node_name = RosNodeName::new("/", &format!("string_publisher_{domain_id}"))
            .expect("valid node name");
        let mut pub_node = pub_ctx
            .new_node(pub_node_name, NodeOptions::new())
            .expect("failed to create publisher node");
        tokio::spawn(pub_node.spinner().unwrap().spin());

        let topic_name = RosName::parse("/speech_status").expect("valid topic name");
        let pub_topic = pub_node
            .create_topic(
                &topic_name,
                ros2_client::MessageTypeName::new(msgs::String::PACKAGE, msgs::String::TYPE_NAME),
                &DEFAULT_PUBLISHER_QOS,
            )
            .expect("create publisher topic");
        let publisher = pub_node
            .create_publisher::<msgs::String>(&pub_topic, None)
            .expect("create publisher");
        publisher.wait_for_subscription(&pub_node).await;

        // Publish a String message in a spawned task
        let test_message = "Hello from ROS2!";
        let msg = msgs::String {
            data: test_message.to_string(),
        };
        tokio::spawn(async move {
            loop {
                publisher
                    .async_publish(msg.clone())
                    .await
                    .expect("publish string");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });

        // Wait for the state change to be received
        let state_change = feed.next().await.expect("feed closed unexpectedly");

        println!(
            "Received state change with {} keys: {:?}",
            state_change.set.len(),
            state_change.set.keys().collect::<Vec<_>>()
        );

        // Verify we received the expected state change with "text" key (mapped from ROS "data")
        let text_key = Key::from("text".to_string());

        assert!(
            state_change.set.contains_key(&text_key),
            "Expected 'text' in state change, got keys: {:?}",
            state_change.set.keys().collect::<Vec<_>>()
        );

        assert_eq!(
            state_change.set.get(&text_key),
            Some(&Some(Value::from(test_message.to_string()))),
            "'text' should be '{}'",
            test_message
        );

        println!(
            "Successfully received String state change: {:?}",
            state_change
        );
    }

    /// Creates a HAL with a Publish-direction String topic, calls `write()`
    /// with a StateChange, and verifies an external subscriber receives the
    /// correctly converted ROS2 message.
    #[tokio::test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "rustdds 0.11 (no unicast-peer or interface config) is reliable on Linux only: \
                  macOS loopback loses its multicast SPDP discovery, and on Windows a participant \
                  fails to open on an adapter with no usable address (os error 10049). Linux CI \
                  runs it; elsewhere, ensure a multicast-capable interface and use `--ignored`."
    )]
    #[cfg(feature = "dds")]
    async fn test_hal_publish_string_via_write() {
        use ros2_client::{Name as RosName, NodeName as RosNodeName, DEFAULT_PUBLISHER_QOS};
        use std::time::Duration;

        // Use an isolated domain to avoid interacting with any locally-running ROS graph.
        let domain_id: u16 = unique_test_domain();

        // Create a config with a Publish-direction String topic
        // field_mappings maps ROS field "data" to the Arora key "text"
        let config = ROS2RobotConfig {
            domain_id: Some(domain_id),
            topics: vec![TopicConfig::new::<msgs::String>(
                "/speech",
                TopicDirection::Publish,
                TopicMapping::StandardMessage {
                    field_mappings: {
                        let mut mappings = std::collections::HashMap::new();
                        mappings.insert("data".to_string(), "text".to_string());
                        mappings
                    },
                },
            )],
            joint_ids: JointIdMapping::Override(HashMap::new()),
            ..Default::default()
        };

        let hal = Ros2Hal::new(config).await.expect("failed to create HAL");

        // Create a separate subscriber node to receive messages from the HAL
        let context_options = ros2_client::ContextOptions::new().domain_id(domain_id);
        let sub_ctx = ros2_client::Context::with_options(context_options)
            .expect("failed to create subscriber context");

        let sub_node_name = RosNodeName::new("/", &format!("string_subscriber_{domain_id}"))
            .expect("valid node name");
        let mut sub_node = sub_ctx
            .new_node(sub_node_name, NodeOptions::new())
            .expect("failed to create subscriber node");
        tokio::spawn(sub_node.spinner().unwrap().spin());

        let topic_name = RosName::parse("/speech").expect("valid topic name");
        // Use DEFAULT_PUBLISHER_QOS for the subscriber topic to match the publisher's QoS
        let sub_topic = sub_node
            .create_topic(
                &topic_name,
                ros2_client::MessageTypeName::new(msgs::String::PACKAGE, msgs::String::TYPE_NAME),
                &DEFAULT_PUBLISHER_QOS,
            )
            .expect("create subscriber topic");
        let subscriber = sub_node
            .create_subscription::<msgs::String>(&sub_topic, None)
            .expect("create subscriber");

        // Give time for DDS discovery between subscriber and the HAL's publisher
        tokio::time::sleep(Duration::from_millis(500)).await;

        // Create a state change to publish
        // Use "text" key which will be mapped to ROS "data" field
        let test_message = "Hello from Arora!";
        let mut state_change = StateChange::new();
        state_change.set.insert(
            Key::from("text".to_string()),
            Some(Value::from(test_message.to_string())),
        );

        // Spawn a task to repeatedly publish via the HAL's write method
        tokio::spawn(async move {
            loop {
                let _ = hal.write(state_change.clone()).await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });

        // `async_take` waits for the next sample, so the timeout is what bounds
        // the wait; a read error is skipped like a missing sample.
        let msg = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match subscriber.async_take().await {
                    Ok((msg, _info)) => break msg,
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        })
        .await
        .expect("timeout waiting for String message");

        println!("Received String message: {:?}", msg);

        // Verify the message content
        assert_eq!(
            msg.data, test_message,
            "Message data should be '{}', got: '{}'",
            test_message, msg.data
        );

        println!("Successfully published and received String: {:?}", msg);
    }

    /// Creates a HAL with a Publish-direction String topic, pushes a
    /// StateChange through `try_send()`, and verifies an external subscriber
    /// receives the correctly converted ROS2 message — published by the HAL's
    /// queued-write task, not the caller.
    #[tokio::test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "rustdds 0.11 (no unicast-peer or interface config) is reliable on Linux only: \
                  macOS loopback loses its multicast SPDP discovery, and on Windows a participant \
                  fails to open on an adapter with no usable address (os error 10049). Linux CI \
                  runs it; elsewhere, ensure a multicast-capable interface and use `--ignored`."
    )]
    #[cfg(feature = "dds")]
    async fn test_hal_publish_string_via_try_send() {
        use ros2_client::{Name as RosName, NodeName as RosNodeName, DEFAULT_PUBLISHER_QOS};
        use std::time::Duration;

        // Use an isolated domain to avoid interacting with any locally-running ROS graph.
        let domain_id: u16 = unique_test_domain();

        // Create a config with a Publish-direction String topic
        // field_mappings maps ROS field "data" to the Arora key "text"
        let config = ROS2RobotConfig {
            domain_id: Some(domain_id),
            topics: vec![TopicConfig::new::<msgs::String>(
                "/speech",
                TopicDirection::Publish,
                TopicMapping::StandardMessage {
                    field_mappings: {
                        let mut mappings = std::collections::HashMap::new();
                        mappings.insert("data".to_string(), "text".to_string());
                        mappings
                    },
                },
            )],
            joint_ids: JointIdMapping::Override(HashMap::new()),
            ..Default::default()
        };

        let hal = Ros2Hal::new(config).await.expect("failed to create HAL");

        // Create a separate subscriber node to receive messages from the HAL
        let context_options = ros2_client::ContextOptions::new().domain_id(domain_id);
        let sub_ctx = ros2_client::Context::with_options(context_options)
            .expect("failed to create subscriber context");

        let sub_node_name = RosNodeName::new("/", &format!("try_send_subscriber_{domain_id}"))
            .expect("valid node name");
        let mut sub_node = sub_ctx
            .new_node(sub_node_name, NodeOptions::new())
            .expect("failed to create subscriber node");
        tokio::spawn(sub_node.spinner().unwrap().spin());

        let topic_name = RosName::parse("/speech").expect("valid topic name");
        // Use DEFAULT_PUBLISHER_QOS for the subscriber topic to match the publisher's QoS
        let sub_topic = sub_node
            .create_topic(
                &topic_name,
                ros2_client::MessageTypeName::new(msgs::String::PACKAGE, msgs::String::TYPE_NAME),
                &DEFAULT_PUBLISHER_QOS,
            )
            .expect("create subscriber topic");
        let subscriber = sub_node
            .create_subscription::<msgs::String>(&sub_topic, None)
            .expect("create subscriber");

        // Give time for DDS discovery between subscriber and the HAL's publisher
        tokio::time::sleep(Duration::from_millis(500)).await;

        // Create a state change to publish
        // Use "text" key which will be mapped to ROS "data" field
        let test_message = "Hello from try_send!";
        let mut state_change = StateChange::new();
        state_change.set.insert(
            Key::from("text".to_string()),
            Some(Value::from(test_message.to_string())),
        );

        // Spawn a task to repeatedly enqueue via the HAL's try_send method;
        // the HAL's queued-write task performs the publishes.
        tokio::spawn(async move {
            loop {
                hal.try_send(&state_change);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });

        // `async_take` waits for the next sample, so the timeout is what bounds
        // the wait; a read error is skipped like a missing sample.
        let msg = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match subscriber.async_take().await {
                    Ok((msg, _info)) => break msg,
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        })
        .await
        .expect("timeout waiting for String message");

        println!("Received String message: {:?}", msg);

        // Verify the message content
        assert_eq!(
            msg.data, test_message,
            "Message data should be '{}', got: '{}'",
            test_message, msg.data
        );

        println!("Successfully published and received String: {:?}", msg);
    }
}

/// What the HAL describes of its keys: from each built-in configuration, and
/// through an Arora device.
#[cfg(test)]
mod keys_tests {
    use super::*;
    use crate::configs;
    use crate::test_fixture::FIXTURE_JOINTS;
    use crate::JointStateConversion;

    fn input(ty: Type) -> KeyMeta {
        KeyMeta::new().editable().of_type(ty)
    }

    fn output(ty: Type) -> KeyMeta {
        KeyMeta::new().of_type(ty)
    }

    /// The fixture model's joints, by ROS name, as a configuration maps them.
    fn fixture_joints() -> HashMap<String, String> {
        FIXTURE_JOINTS
            .iter()
            .map(|(ros, id)| (ros.to_string(), id.to_string()))
            .collect()
    }

    fn joint_targets(keys: &mut HashMap<Key, KeyMeta>) -> Vec<(String, KeyMeta)> {
        let mut found = Vec::new();
        for (_, id) in FIXTURE_JOINTS {
            for key in target_keys(id, "position") {
                found.push((
                    key.get_path().to_string(),
                    keys.remove(&key).expect("a target"),
                ));
            }
        }
        found
    }

    /// NAO: joint states in, joint angles, trajectories and speech out.
    #[test]
    fn nao_describes_its_joints_trajectory_and_speech() {
        let mut keys = keys_of(&configs::nao::create_config(), &fixture_joints());
        for (key, meta) in joint_targets(&mut keys) {
            assert_eq!(meta, input(Type::F64), "{key}");
        }
        for (_, id) in FIXTURE_JOINTS {
            for component in ["position", "velocity", "effort"] {
                assert_eq!(
                    keys.remove(&Key::new(format!("{id}.{component}"))),
                    Some(output(Type::F64))
                );
            }
        }
        let trajectory = keys
            .remove(&Key::from("common.target_trajectory"))
            .expect("the trajectory input");
        assert!(trajectory.editable);
        assert_eq!(trajectory.ty, Some(Type::KeyValue));
        assert_eq!(keys.remove(&Key::from("text")), Some(input(Type::String)));
        assert!(keys.is_empty(), "{keys:?}");
    }

    /// Quori: joint states in, a joint-state mapping onto a
    /// `Float64MultiArray` command out.
    #[test]
    fn quori_describes_its_joint_commands_and_states() {
        let mut keys = keys_of(&configs::quori::create_config(), &fixture_joints());
        assert_eq!(joint_targets(&mut keys).len(), 4);
        assert_eq!(
            keys.len(),
            6,
            "position, velocity, effort per joint: {keys:?}"
        );
        assert!(keys.values().all(|meta| *meta == output(Type::F64)));
    }

    /// A built-in configuration with a joint command topic describes each
    /// joint's two target forms as `F64` inputs, one that speaks its text
    /// key; none describes the standard-message fields of other types
    /// (Pepper's tablet image, a `Twist`, a trajectory's renamed fields).
    #[test]
    fn every_configuration_describes_its_joint_targets() {
        for (name, config, speaks) in [
            ("nao", configs::nao::create_config(), true),
            ("pepper", configs::pepper::create_config(), true),
            ("quori", configs::quori::create_config(), false),
            ("ur3", configs::ur3::create_config(), false),
            ("ur5", configs::ur5::create_config(), false),
            ("g1", configs::unitree_g1::create_config(), false),
        ] {
            let mut keys = keys_of(&config, &fixture_joints());
            let commands = config.topics.iter().any(|topic| {
                matches!(
                    topic.direction,
                    TopicDirection::Publish | TopicDirection::Both
                ) && !matches!(
                    topic.mapping,
                    TopicMapping::StandardMessage { .. } | TopicMapping::JointTrajectory
                )
            });
            if commands {
                for (key, meta) in joint_targets(&mut keys) {
                    assert_eq!(meta, input(Type::F64), "{name}: {key}");
                }
            }
            assert_eq!(
                keys.contains_key(&Key::from("text")),
                speaks,
                "{name}: {keys:?}"
            );
            for key in [
                "image_data",
                "velocity.x",
                "rotation.z",
                "tool_speed.x",
                "positions",
            ] {
                assert!(!keys.contains_key(&Key::from(key)), "{name}: {key}");
            }
        }
    }

    /// A joint whose id is no root name is reported, not commanded; a
    /// `String` topic received with no mapping of `data` reports `data`.
    #[test]
    fn a_namespaced_joint_is_reported_only_and_unmapped_text_is_data() {
        let config = ROS2RobotConfig {
            topics: vec![
                TopicConfig::new::<msgs::JointState>(
                    "/joint_states",
                    TopicDirection::Both,
                    TopicMapping::JointState {
                        conversion: JointStateConversion::Standard,
                    },
                ),
                TopicConfig::new::<msgs::String>(
                    "/heard",
                    TopicDirection::Subscribe,
                    TopicMapping::StandardMessage {
                        field_mappings: HashMap::new(),
                    },
                ),
            ],
            ..Default::default()
        };
        let joints = HashMap::from([
            ("Head".to_string(), "head".to_string()),
            ("Arm".to_string(), "arm/elbow".to_string()),
            ("Odd".to_string(), "odd.joint".to_string()),
        ]);
        let keys = keys_of(&config, &joints);
        let mut paths: Vec<&str> = keys.keys().map(Key::get_path).collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                "arm/elbow.effort",
                "arm/elbow.position",
                "arm/elbow.velocity",
                "data",
                "head.effort",
                "head.position",
                "head.target_position",
                "head.velocity",
                "head/target.position",
                "odd.joint.effort",
                "odd.joint.position",
                "odd.joint.velocity"
            ]
        );
        assert_eq!(keys[&Key::from("data")], output(Type::String));
    }

    /// The built-in configurations that declare a topic of a type the HAL
    /// cannot publish (UR3 and G1 a `Twist`, Pepper an `Image` and a `Twist`)
    /// still start; the HAL skips that topic. The HAL's node needs no peer.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_configuration_with_an_unsupported_publisher_starts() {
        for (name, mut config) in [
            ("ur3", configs::ur3::create_config()),
            ("g1", configs::unitree_g1::create_config()),
            ("pepper", configs::pepper::create_config()),
        ] {
            config.domain_id = Some(rand::random_range(1..=200));
            config.model_glb_path = Some(crate::test_fixture::fixture_glb_path());
            let hal = Ros2Hal::new(config).await;
            assert!(hal.is_ok(), "{name}: {:?}", hal.err());
        }
    }

    /// Through an Arora device: it lists the HAL's keys with their meta, takes
    /// a remote write to an input, and refuses one to an output or to a key
    /// the HAL does not describe. The HAL's node needs no peer for that; its
    /// topics are its own, so no other test's subscriber hears its command.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(
        all(feature = "dds", windows),
        ignore = "on Windows, a rustdds 0.11 participant fails to open on an adapter with no \
                  usable address (os error 10049). Linux CI runs it; to try it here, use \
                  `--ignored`."
    )]
    async fn a_device_opens_the_described_inputs() {
        let config = ROS2RobotConfig {
            domain_id: Some(rand::random_range(1..=200)),
            topics: vec![
                TopicConfig::new::<msgs::JointState>(
                    "/describe_keys_test/joint_states",
                    TopicDirection::Subscribe,
                    TopicMapping::JointState {
                        conversion: JointStateConversion::Standard,
                    },
                ),
                TopicConfig::new::<msgs::JointAnglesWithSpeed>(
                    "/describe_keys_test/joint_angles",
                    TopicDirection::Publish,
                    TopicMapping::JointAngles,
                ),
            ],
            joint_ids: JointIdMapping::Override(HashMap::from([(
                "HeadYaw".to_string(),
                "head_yaw".to_string(),
            )])),
            ..Default::default()
        };
        let hal = Ros2Hal::new(config).await.expect("create the HAL");
        let mut device = arora::Arora::builder()
            .with_hal(Box::new(hal))
            .build()
            .expect("build the device");
        let caller = device.caller();

        let keys = settle(&mut device, caller.list_keys(Some("head_yaw".to_string())))
            .expect("list the keys");
        let listed: Vec<(&str, bool)> = keys
            .iter()
            .map(|(path, meta)| (path.as_str(), meta.editable))
            .collect();
        assert_eq!(
            listed,
            vec![
                ("head_yaw.effort", false),
                ("head_yaw.position", false),
                ("head_yaw.target_position", true),
                ("head_yaw.velocity", false),
                ("head_yaw/target.position", true),
            ]
        );
        assert!(keys.iter().all(|(_, meta)| meta.ty == Some(Type::F64)));

        settle(
            &mut device,
            caller.update(StateChange::set(
                "head_yaw/target.position",
                Value::F64(0.5),
            )),
        )
        .expect("an input");
        for (key, value, why) in [
            ("head_yaw.position", Value::F64(0.5), "not an input"),
            ("head_roll.target_position", Value::F64(0.5), "not an input"),
            ("head_yaw.target_position", Value::I64(1), "declared type"),
        ] {
            let refused = settle(&mut device, caller.update(StateChange::set(key, value)))
                .expect_err("refused");
            assert!(refused.to_string().contains(why), "{key}: {refused}");
        }
    }

    /// Step `device` until `reply` is answered.
    fn settle<T>(device: &mut arora::Arora, reply: impl std::future::Future<Output = T>) -> T {
        use futures::FutureExt;
        let mut reply = std::pin::pin!(reply);
        for _ in 0..8 {
            device
                .step(std::time::Duration::from_millis(10))
                .expect("step");
            if let Some(answer) = reply.as_mut().now_or_never() {
                return answer;
            }
        }
        panic!("no answer after eight steps");
    }
}
