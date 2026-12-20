//! Independent slot arithmetic. Each unbound stage in this family has
//! one account. Bound workers keep their slots until their task lands.
#[derive(Clone, Debug)]
pub(super) struct Case {
    pub limits: [usize; 4],
    pub held: [Vec<usize>; 3],
    pub stages: [Vec<usize>; 3],
}

impl Case {
    pub fn occupied(&self) -> [usize; 4] {
        let mut used = [0; 4];
        for &account in self.held.iter().flatten() {
            used[account] += 1;
        }
        used
    }

    // Every partial order is a prefix of a permutation. Try all six,
    // including when an earlier one worked or a cut exceeded a limit.
    pub fn longest(&self) -> (usize, [usize; 3]) {
        [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ]
        .into_iter()
        .map(|order| {
            let mut used = self.occupied();
            for (count, &n) in order.iter().enumerate() {
                let mut peak = used;
                for &account in &self.stages[n] {
                    peak[account] += 1;
                    if peak[account] > self.limits[account] {
                        return (count, order);
                    }
                }
                for &account in &self.held[n] {
                    used[account] -= 1;
                }
            }
            (3, order)
        })
        .max()
        .unwrap()
    }

    // Only the requested worker can move. Compare the best real move
    // with staying put, retaining the earliest offered maximum.
    pub fn choice(
        &self,
        n: usize,
        release: Option<usize>,
        bind_stage: bool,
        offers: &[usize],
    ) -> Option<usize> {
        let mut base = self.clone();
        if let Some(old) = release {
            let slot = base.held[n].iter().position(|&a| a == old).unwrap();
            base.held[n].remove(slot);
        }
        if bind_stage {
            assert_eq!(offers, &[base.stages[n].remove(0)]);
        }
        let used = base.occupied();
        let mut best = self.longest().0;
        let mut answer = None;
        for &account in offers {
            if used[account] >= self.limits[account] {
                continue;
            }
            let mut after = base.clone();
            after.held[n].push(account);
            let count = after.longest().0;
            if count > best || (count == best && answer.is_none()) {
                best = count;
                answer = Some(account);
            }
        }
        answer
    }
}
