<script lang="ts">
  import { clusterSamples, fmt, median, values } from "./data";

  let { clients }: { clients: number } = $props();
  const hosts = ["cluster", "foundationdb-cluster"];
  const groups = [
    {
      title: "Upload from the client",
      work: "upload",
      prefix: "upload",
      steps: [
        ["Prepare file", "prepare"], ["Reserve space", "reserve"], ["Send file", "put"],
        ["Register chunks", "edges"], ["Sign and commit", "commit"],
      ],
    },
    {
      title: "Download on the server",
      work: "download",
      prefix: "download",
      steps: [
        ["Find session", "session_lookup"], ["Check rate limit", "session_budget"],
        ["Check access", "chunk_authorize"], ["Read from S3", "object_read"],
      ],
    },
    {
      title: "Inside the upload’s “Send file” step",
      work: "upload",
      prefix: "group",
      steps: [
        ["Wait for a slot", "wait"], ["Prepare metadata", "prepare"],
        ["Write to S3", "put"], ["Publish objects", "publish"],
      ],
    },
  ];
  const panels = $derived(groups.map(({ title, work, prefix, steps }) => {
    const rows = steps.map(([name, field]) => ({
      name,
      times: hosts.map((backend) =>
        median(values(clusterSamples, prefix + "_" + field + "_ms", { clients, backend, work }))),
    }));
    return { title, rows, max: Math.max(...rows.flatMap((r) => r.times)) };
  }));
</script>

<div class="two stages" aria-live="polite">
  {#each panels as panel, i}
    <section class="panel">
      <h2>{panel.title}</h2>
      <table aria-label={panel.title}>
        <thead>
          <tr>
            <th scope="col">Step · ms</th>
            <th scope="col">PG 19</th>
            <th scope="col">FDB</th>
          </tr>
        </thead>
        <tbody>
          {#each panel.rows as row}
            <tr>
              <th scope="row">{row.name}</th>
              {#each row.times as ms, index}
                <td>
                  <div class="measure">
                    <div class="track" aria-hidden="true">
                      <div class={["fill", { second: index === 1 }]} style:width={100 * ms / panel.max + "%"}></div>
                    </div>
                    <span>{ms > 0 && ms < .01 ? "<0.01" : fmt(ms, 2)}</span>
                  </div>
                </td>
              {/each}
            </tr>
          {/each}
        </tbody>
      </table>
      {#if i === 1}
        <p class="note">The download timers cover server work through the S3 read. They exclude delivery to the client.</p>
      {/if}
    </section>
  {/each}
</div>
<p class="caption">
  PostgreSQL 19 and FoundationDB · One 256 KiB file · Median of three trial averages.
  Each panel has its own scale. The bottom panel is part of the upload.
</p>

<style>
  .stages section:last-child { grid-column: 1 / -1 }
  table { table-layout: fixed; margin-top: 10px }
  th:first-child { width: 33%; text-align: left }
  td, th { text-align: right; padding: 8px 5px }
  .measure { display: grid; grid-template-columns: minmax(0, 1fr) 57px; align-items: center; gap: 8px }
  .track { height: 9px }
  .second { background: var(--teal) }
  @media (max-width: 940px) {
    .measure { grid-template-columns: auto; gap: 4px }
    .track { grid-row: 2; height: 5px }
    .stages section { padding: 16px 12px }
    td, th { padding: 6px 4px; font-size: 12px }
    th:first-child { width: 38% }
  }
  @media print {
    td, th { padding-block: 4px; line-height: 1.28 }
    .stages section { padding: 12px }
    .measure { grid-template-columns: minmax(0, 1fr) 45px; gap: 4px }
    .track { grid-row: 1; height: 6px }
    table { margin-top: 6px }
    .stages .note { font-size: 11px; margin-top: 8px }
    .stages { gap: 10px }
  }
</style>
