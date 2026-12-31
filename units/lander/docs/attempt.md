# Attempt

### Attempt

- **Places.** The attempt binds every event kind that the judge reads, the rules,
  each work document, the risk document and the set of owner threads. The hub is asked when each
  stream was made before the reads that count. `after` is a document's revision,
  the set's last sequence from that answer, or how far EVT was read.
- **Visit.** `doc.lander.visits.<repo>` keeps the visit, the receiver's last
  source move when supplied, and the EVT observation watermark. A review, sign-off
  or build of this head counts only if the hub stored it after the second of that
  move was over. An earlier saved visit boundary or a newer recognized Forge push
  can make the cutoff stricter. With an older receiver that omits the move time,
  the observation watermark still applies. EVT places are taken anew when EVT is
  remade. Lines 2, 3 and 5 name evidence that predates its cutoff. The operator's
  same-head review retry is tracked in hgl-ai#6856 (PR #6871).
- **No answer.** The receiver refuses a question about a PR that is not open onto `main`,
  that was pushed to `refs/for/`, or whose source branch or its history is gone. The record
  keeps that with the place that told of the head, and the log has what the push said. The
  lander asks again once Forge tells of the head again or of an edit that can have moved the
  base, or at each look while an ask names the PR. Only then does the health check `landing`
  name it. These refusals are known by the receiver's words. Any other failure, such as a
  lost connection or a branch that still moves, is asked about again after `retry_seconds`,
  and `landing` names it until then.
- **Issues.** The question names each issue of the risk document in the PR's own
  repository. If the refreshed document names one more,
  there is no attempt and the next look asks again.
- **Count.** The first attempts of each repository are kept by outcome: landed,
  refused by the hub (with the place), refused for another reason, or unknown. An
  unknown one was pushed and counts as a hub refusal, since a refusal under the receiver's
  locks may not reach the lander. The forge's log has its reason under the nonce. An
  attempt that did not land, and whose lander stopped or lost its lease, is `not known
  whether pushed`. It is one of those counted and no hub refusal. The
  health check `attempts` shows the count and warns above the share. Then ask
  the architect (#2410).
