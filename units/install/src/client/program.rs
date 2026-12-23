//! The program of a single service, taken back from the pair that deploy rolled.
use super::*;

impl Host {
    /// Put the reviewed `program` into the place of the staged one of each of `apps`. Their
    /// launchers and settings stay.
    pub fn adopt_program(&mut self, apps: &[&str], program: &Path, sha256: &str) -> Result<()> {
        let mut settings = self.settings()?;
        let open = launch::settle(self, &mut settings)?;
        let dir = self.base.join("services/bin");
        let places: Vec<_> = apps.iter().map(|app| dir.join(app)).collect();
        ensure!(
            open.iter().all(|path| places.contains(path)),
            "a replacement was interrupted. Repeat its stage first"
        );
        let prior = (self.tables.clone(), settings.clone());
        let mut bundle = launch::Bundle::default();
        bundle.replacing(true);
        for place in places {
            bundle.adopted(place, program, sha256)?;
        }
        let ready = bundle.check(self, &mut settings)?;
        self.preflight(&settings)?;
        self.announce(prior, &ready)?;
        ready.publish(self)?;
        self.save(&settings)
    }
}
