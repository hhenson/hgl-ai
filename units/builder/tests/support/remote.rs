//! Shared recorded Linux `session-ssh` fixture for integration targets.
use crate::builder_crate::{
    build::Platform,
    exec::{
        Cancel, Executor as _, Workspace,
        ssh::{Conn, Dialect, Ssh, set_helper_source},
    },
    lane::Settings,
    waits::Live,
};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

pub struct Remote {
    _tmp: tempfile::TempDir,
    pub root: PathBuf,
    pub place: PathBuf,
}

impl Remote {
    pub fn new() -> Self {
        let exe = Path::new("bin/hgl-ai-builder");
        set_helper_source(if exe.is_file() {
            exe.canonicalize().unwrap()
        } else {
            env!("CARGO_BIN_EXE_hgl-ai-builder").into()
        });
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let place = root.join("place");
        for dir in ["src", "build", "tmp"] {
            fs::create_dir_all(place.join(dir)).unwrap();
        }
        for name in ["tree", "checks", "cap"] {
            std::os::unix::fs::symlink(support(name), root.join(name)).unwrap();
        }
        mkfifo(&root.join("never"));
        fs::write(root.join("host.toml"), waits("1s")).unwrap();
        Self {
            _tmp: tmp,
            root,
            place,
        }
    }

    pub fn path(&self, name: &str) -> String {
        self.root.join(name).to_str().unwrap().into()
    }

    /// Its steps wait for one second for the output that a lost command holds open.
    pub fn unowned(&self) -> Ssh {
        self.unowned_with(Live::of(self.root.join("host.toml")))
    }

    pub fn unowned_with(&self, waits: Live) -> Ssh {
        self.unrecorded(waits).recorded()
    }

    pub fn unrecorded(&self, waits: Live) -> Ssh {
        self.unrecorded_with(waits, support("session-ssh"))
    }

    pub fn unrecorded_with(&self, waits: Live, program: PathBuf) -> Ssh {
        let proxy = self.root.join("proxy");
        let alias = self.root.to_str().unwrap();
        let conn = Conn::direct("host-a", alias, program, &proxy, Dialect::Posix).unwrap();
        assert!(conn.check());
        Ssh::new(
            Platform::Linux,
            Dialect::Posix,
            alias,
            Default::default(),
            conn,
        )
        .with_cap(&self.path("cap"))
        .with_waits(waits)
    }

    pub fn ssh(&self, owner: i128) -> Ssh {
        Self::owned(self.unowned(), owner)
    }

    pub fn ssh_program(&self, owner: i128, program: PathBuf) -> Ssh {
        let waits = Live::of(self.root.join("host.toml"));
        Self::owned(self.unrecorded_with(waits, program).recorded(), owner)
    }

    pub fn owned(ssh: Ssh, owner: i128) -> Ssh {
        ssh.set_owner(owner, 1).unwrap();
        ssh.take_over(&Cancel::default()).unwrap();
        ssh
    }

    pub fn settings(&self) -> Settings {
        let cfg = json!({"host":"host-a","root":self.root.join("proxy"),"tree":"unused","checks":"unused","toolchain":"example","remote":{
                "alias":self.root,"root":self.root,"platform":"linux","arch":"x86_64",
                "dialect":"sh","ssh":support("session-ssh"),"tree":self.path("tree"),
                "checks":self.path("checks"),"cap":self.path("cap")}});
        serde_json::from_value(cfg).unwrap()
    }

    pub fn workspace(&self) -> Workspace {
        let dir = |name: &str| self.place.join(name).to_str().unwrap().to_owned();
        Workspace {
            src: dir("src"),
            build: dir("build"),
            tmp: dir("tmp"),
            job: Some(self.place.to_str().unwrap().into()),
            clone: None,
            base_sha: None,
            slot: true,
        }
    }
}

pub fn mkfifo(path: &Path) {
    let made = Command::new("mkfifo").arg(path).status();
    assert!(made.unwrap().success());
}

/// A host file whose steps wait this long for the rest of their output.
pub fn waits(step_output: &str) -> String {
    format!("[builder.waits]\nstep_output = '{step_output}'\n")
}

pub fn support(name: &str) -> PathBuf {
    Path::new("tests/support")
        .join(name)
        .canonicalize()
        .unwrap()
}
