use strict;
use warnings;

sub edit {
    my ($path, $changes) = @_;
    open my $in, '<', $path or die $!;
    local $/;
    my $text = <$in>;
    close $in;
    for my $change (@$changes) {
        my ($old, $new) = @$change;
        $old =~ s/\\n/\n/g;
        $new =~ s/\\n/\n/g;
        my $count = () = $text =~ /\Q$old\E/g;
        die "expected one match in $path, got $count for $old" unless $count == 1;
        $text =~ s/\Q$old\E/$new/;
    }
    open my $out, '>', $path or die $!;
    print {$out} $text;
    close $out;
}

edit('units/builder/src/service/run.rs', [
    [
        '        let history = self.history_for(h.as_ref(), &mut Row::of(&mut d)).await?;\n        let r = &mut d.value;',
        '        let r = &mut d.value;'
    ],
    [
        '        if r["purpose"] == "gate"\n            && r["replaces"].is_null()',
        '        let history = self.history_for(h.as_ref(), &mut Row::of(&mut d), cancel).await?;\n        if r["purpose"] == "gate"\n            && r["replaces"].is_null()'
    ],
    [
        '    pub(super) async fn landed_work(&self, h: &dyn Hub, r: &Value) -> Result<Option<Summary>> {',
        '    pub(super) async fn landed_work(\n        &self,\n        h: &dyn Hub,\n        r: &Value,\n        cancel: &Cancel,\n    ) -> Result<Option<Summary>> {'
    ],
    [
        '        let history = self.history(h).await?;\n        for doc in history.values().rev() {',
        '        let history = self.history_with(h, None, cancel).await?;\n        for doc in history.values().rev() {'
    ],
    [
        'self.landed_work(h.as_ref(), r).await?',
        'self.landed_work(h.as_ref(), r, cancel).await?'
    ],
    [
        '        error: anyhow::Error,\n    ) -> Result<anyhow::Error> {',
        '        error: anyhow::Error,\n        cancel: &Cancel,\n    ) -> Result<anyhow::Error> {'
    ],
    [
        '        let history = self.history(h).await?;\n        let rows = values(&history);',
        '        let history = self.history_with(h, None, cancel).await?;\n        let rows = values(&history);'
    ],
    [
        'self.not_prepared(h.as_ref(), &mut d, waiting, None, error);',
        'self.not_prepared(h.as_ref(), &mut d, waiting, None, error, cancel);'
    ],
    [
        'self.not_prepared(h.as_ref(), &mut d, waiting, claim, error);',
        'self.not_prepared(h.as_ref(), &mut d, waiting, claim, error, cancel);'
    ],
    [
        '    pub(super) async fn repacks(&self, h: &dyn Hub, r: &Value) -> Result<bool> {',
        '    pub(super) async fn repacks(&self, h: &dyn Hub, r: &Value, cancel: &Cancel) -> Result<bool> {'
    ],
    [
        'self.repacks(h.as_ref(), r).await?',
        'self.repacks(h.as_ref(), r, cancel).await?'
    ],
    [
        '            "req.builder.artifact" => match self.replies.taken(h.as_ref(), m) {\n                Some(gone) => Ok(gone),\n\n                None => self.read(h.as_ref(), m).await,',
        '            "req.builder.artifact" => match self.replies.taken(h.as_ref(), m) {\n                Some(gone) => Ok(gone),\n                None => self.read(h.as_ref(), m).await,'
    ]
]);
edit('units/builder/src/service/progress.rs', [[
    '        let history = self.history(h.as_ref()).await?;',
    '        let history = self.history_with(h.as_ref(), None, &cancel).await?;'
]]);
edit('units/builder/src/service/packages.rs', [
    [
        '        mut job: Prepared,\n    ) -> Result<Prepared> {',
        '        mut job: Prepared,\n        cancel: &Cancel,\n    ) -> Result<Prepared> {'
    ],
    [
        '        let history = self.history(h).await?;',
        '        let history = self.history_with(h, None, cancel).await?;'
    ],
    [
        '            return self.prepare_packages(h, r, job).await;',
        '            return self.prepare_packages(h, r, job, cancel).await;'
    ]
]);
edit('units/builder/src/service/tests/serving.rs', [[
    '        let resolve = worker.prepare_packages(site.h.as_ref(), &input, job);',
    '        let resolve = worker.prepare_packages(site.h.as_ref(), &input, job, &Default::default());'
]]);
