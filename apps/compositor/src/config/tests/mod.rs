mod document;
mod outputs;
mod requests;
mod saving;
mod startup;

use super::*;
use std::{fs, thread};

struct Fixture {
    root: PathBuf,
    config: Option<Coordinator>,
    epoch: String,
    owner: String,
    sequence: u64,
}
impl Fixture {
    fn new(text: Option<&str>) -> Self {
        let root =
            std::env::temp_dir().join(format!("floaters-config-{}", files::token().unwrap()));
        fs::create_dir(&root).unwrap();
        if let Some(text) = text {
            fs::write(root.join("config.toml"), text).unwrap();
        }
        let config = Coordinator::open(
            root.join("config.toml"),
            root.join("state"),
            Defaults {
                cursor_theme: "default".into(),
                cursor_size: 24,
                keyboard: schema::Keyboard::default(),
                locks: BTreeMap::new(),
            },
            false,
        )
        .unwrap();
        let mut fixture = Self {
            root,
            config: Some(config),
            epoch: String::new(),
            owner: String::new(),
            sequence: 0,
        };
        fixture.settle();
        let (owner, state) = fixture.c().subscribe(Instant::now()).unwrap();
        fixture.owner = owner;
        fixture.epoch = state["client_epoch"].as_str().unwrap().into();
        fixture
    }
    fn c(&mut self) -> &mut Coordinator {
        self.config.as_mut().unwrap()
    }
    fn settle(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            self.c().poll(Instant::now());
            if self.c().initialized
                && self.c().pending.is_none()
                && self.c().replacement.is_none()
                && self.c().deferred_source.is_none()
                && self.c().deferred_startup.is_none()
            {
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
        panic!("configuration did not settle: {}", self.c().snapshot());
    }
    fn id(&mut self) -> RequestId {
        self.sequence += 1;
        RequestId {
            epoch: self.epoch.clone(),
            sequence: self.sequence,
        }
    }
    fn apply(&mut self, edit: Edit, save: bool) -> (RequestId, Value) {
        let id = self.id();
        let expected = self.c().identities.clone();
        let response = self
            .c()
            .request(
                &Command::Apply {
                    request_id: id.clone(),
                    expected,
                    edit,
                    save,
                },
                Instant::now(),
            )
            .unwrap();
        (id, response)
    }
    fn acquire(&mut self) -> (String, Expected) {
        let request_id = self.id();
        let owner = self.owner.clone();
        let expected = self.c().identities.clone();
        self.c()
            .request(
                &Command::AcquirePreview {
                    request_id,
                    owner,
                    expected: expected.clone(),
                },
                Instant::now(),
            )
            .unwrap();
        self.settle();
        (self.c().lease.as_ref().unwrap().id.clone(), expected)
    }
    fn preview(
        &mut self,
        lease: &str,
        expected: &Expected,
        sequence: u64,
        edit: Edit,
    ) -> RequestId {
        let request_id = self.id();
        let owner = self.owner.clone();
        self.c()
            .request(
                &Command::Preview {
                    request_id: request_id.clone(),
                    owner,
                    lease: lease.into(),
                    expected: expected.clone(),
                    sequence,
                    edit,
                },
                Instant::now(),
            )
            .unwrap();
        request_id
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.config.take();
        fs::remove_dir_all(&self.root).unwrap();
    }
}
fn patch(path: &str, value: Value) -> Edit {
    Edit::Patch {
        fields: BTreeMap::from([(path.into(), value)]),
    }
}
fn state(f: &mut Fixture, id: &RequestId) -> Value {
    f.c().status(id, Instant::now()).unwrap()
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(128))]
    #[test]
    fn arbitrary_utf8_documents_are_bounded_and_do_not_panic(text in ".{0,70000}") {
        let _result=schema::parse(&text);
    }
    #[test]
    fn valid_visual_preferences_roundtrip_without_changing_other_fields(
        scale in 0.0f64..=2.0, enabled in proptest::bool::ANY,
        curve in proptest::array::uniform4(0.0f64..=1.0),
        red in 0.0f32..=1.0, green in 0.0f32..=1.0, blue in 0.0f32..=1.0
    ) {
        let before=Document::default();let mut after=before.clone();
        after.animations.duration_scale=scale;after.animations.enabled=enabled;after.animations.curve=curve;
        after.decorations.title_active=[red,green,blue,1.];
        let text=schema::render("# property test\nschema_version=1\n",&before,&after).unwrap();
        proptest::prop_assert_eq!(schema::parse(&text).unwrap(),after);
        proptest::prop_assert!(text.starts_with("# property test\n"));
    }
}

fn pump(f: &mut Fixture, backend: &mut crate::outputs::FakeBackend, now: Instant) {
    use crate::outputs::OutputBackend;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        // Publication is paced from real time; later instants simulate waiting.
        let now = now.max(Instant::now());
        f.c().update_topology(
            json!({"fake": true}),
            Topology::new(backend.describe()),
            now,
        );
        f.c().poll(now);
        if let Some((transaction, plan)) = f.c().output_request(now) {
            let result = backend.apply(&plan);
            f.c().update_topology(
                json!({"fake": true}),
                Topology::new(backend.describe()),
                now,
            );
            f.c().output_applied(transaction, result, now);
        }
        if f.c().pending.is_none() && f.c().replacement.is_none() {
            return;
        }
        thread::sleep(Duration::from_millis(1));
    }
    panic!(
        "outputs did not settle: {} {}",
        f.c().snapshot()["transaction"],
        f.c().snapshot()["trial"]
    );
}

#[test]
fn the_default_file_parses_to_the_defaults() {
    let document = schema::parse(files::DEFAULT_SOURCE).expect("default file parses");
    assert_eq!(document, Document::default());
}
