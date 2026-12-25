<script lang="ts">
  import Choice from "./Choice.svelte";
  import { clock, fmt, median, recoverySamples, size, sum, values } from "./data";

  const trials = (scenario: string, field: string) => values(recoverySamples, field, { scenario });
  const gap = (scenario: string, field = "restart_ack_gap_ms") => trials(scenario, field).map((v) => v / 1000);
  const plots = [
    {
      name: "PostgreSQL 19",
      series: [
        { label: "Promotion", seconds: gap("postgres") },
        { label: "Stalled socket", seconds: gap("stalled") },
      ],
      note: "A synchronous standby takes over. In the second drill the old connection stops responding.",
    },
    {
      name: "FoundationDB 7.4.8",
      series: [
        { label: "One process", seconds: gap("foundationdb", "single_loss_ack_gap_ms") },
        { label: "Full restart", seconds: gap("foundationdb") },
      ],
      note: "One log and storage process stops. After repair, all seven stop for nine seconds.",
    },
  ];
  const rows = [
    { scenario: "postgres", label: "PG · Promotion" },
    { scenario: "stalled", label: "PG · Stalled" },
    { scenario: "foundationdb", label: "FDB · Both stages" },
  ].map(({ scenario, label }) => ({
    label,
    acks: sum(trials(scenario, "acknowledged")),
    verified: sum(trials(scenario, "verified")),
    files: sum(trials(scenario, "files_checked")),
    retries: sum(trials(scenario, "retries")),
  }));
  const restored = sum(trials("foundationdb", "restored_files"));
  const checked = sum(trials("foundationdb", "verified_payload_bytes"));
  let statistic = $state("median");
  const aggregate = (v: number[]) => statistic === "median" ? median(v) : Math.max(...v);
  const max = $derived(Math.max(...plots.flatMap((p) => p.series.map((s) => aggregate(s.seconds)))));
</script>

<div class="controls">
  <h2>Longest wait for a write acknowledgment</h2>
  <Choice label="Recovery statistic" value={statistic} select={(v) => statistic = v}
    options={[{label: "Median", key: "median"}, {label: "Worst trial", key: "worst"}]} />
</div>
<div class="two" aria-live="polite">
  {#each plots as plot, index}
    <section class={["panel", "outage", {teal: index === 1}]}>
      <h2>{plot.name}</h2>
      <div class="bars">
        {#each plot.series as series}
          {const value = $derived(aggregate(series.seconds))}
          <div class="bar-row">
            <span>{series.label}</span>
            <div class="track" aria-hidden="true">
              <div class="fill" style:width={100 * value / max + "%"}></div>
            </div>
            <b>{clock(value)}</b>
          </div>
        {/each}
      </div>
      <p class="note">{plot.note}</p>
    </section>
  {/each}
</div>
<section class="panel series">
  <div class="section-head">
    <h2>Verification after restart</h2>
    <span class="hint">Totals across all trials</span>
  </div>
  <table>
    <thead>
      <tr>
        <th scope="col">Drill</th><th scope="col">Acks</th><th scope="col">Verified</th>
        <th scope="col">Retries</th><th scope="col">Files</th>
      </tr>
    </thead>
    <tbody>
      {#each rows as row}
        <tr>
          <th scope="row">{row.label}</th><td>{fmt(row.acks, 0)}</td><td>{fmt(row.verified, 0)}</td>
          <td>{fmt(row.retries, 0)}</td><td>{row.files}</td>
        </tr>
      {/each}
    </tbody>
  </table>
</section>
<p class="caption">
  The failure scenarios differ. All use one machine. A separate FoundationDB backup and
  object restore check recovered {restored} files and verified {size(checked)} of payloads across three trials.
</p>
<details>
  <summary>How interruptions and recovery were tested</summary>
  <div class="method">
    <p>
      Each trial measures the longest pause in acknowledgments for any writer during each event.
      The two charts use the same time scale. The single-process window ends after 100 further
      acknowledgments. The full restart window begins after replication has recovered.
    </p>
    <p>
      Clients alternate between two APIs and retry identical signed batches. A third API reads back
      every acknowledged record. Each trial checks eight file transfers before the event and eight
      more afterward. API readiness, object storage and a single active maintenance leader are checked too.
    </p>
    <p>
      These local drills do not test a complete host or zone failure. The durations are observations
      from a small fixture. They cannot predict how long a production cutover or restore would take.
    </p>
  </div>
</details>

<style>
  .outage .bars { margin-top: 18px }
  .outage .bar-row { grid-template-columns: 97px 1fr 62px }
  .outage .bar-row b { min-width: 0 }
  @media (max-width: 880px) {
    .outage .bar-row { font-size: 12px; grid-template-columns: 86px 1fr 54px }
  }
</style>
