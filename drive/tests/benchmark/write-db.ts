// Private, disposable PostgreSQL server. No network listener, no deployment
// credentials. Count the statements seen by PostgreSQL, including retries.
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

export function writeDatabase() {
  const root = mkdtempSync(join(tmpdir(), "sync-write-"));
  const data = join(root, "store");
  const log = join(root, "queries");
  const url = join(root, "url");
  let started = false;
  const run = (command: string, args: string[]) => execFileSync(command, args, {stdio:"pipe", encoding:"utf8"});
  const close = () => {
    if (started) run("pg_ctl", ["-D", data, "-m", "fast", "-w", "stop"]);
    rmSync(root, {recursive:true,force:true});
  };
  try {
    const version = run("postgres",["-V"]).trim();
    run("initdb",["-D",data,"--no-locale","--encoding=UTF8","--auth-local=trust","--auth-host=reject","-U","fixture"]);
    writeFileSync(join(data,"postgresql.auto.conf"),
      "listen_addresses = ''\nunix_socket_directories = '" + root.replaceAll("'","''") + "'\n" +
      "log_statement = 'all'\nlog_parameter_max_length = 0\nlog_line_prefix = '%a %p '\n");
    run("pg_ctl",["-D",data,"-l",log,"-w","start"]);
    started = true;
    writeFileSync(url,"host='" + root.replace(/[\\']/g,"\\$&") + "' user=fixture dbname=postgres sslmode=disable\n",{mode:0o600});
    return {version,settings:{FSYNC_DATABASE_URL_FILE:url},close,
      observe() {
        const start = statSync(log).size;
        return () => {
          return countDatabaseWork(readFileSync(log).subarray(start).toString());
        };
      }};
  } catch(error) {close(); throw error;}
}

export function countDatabaseWork(log:string) {
  const active = new Set<string>();
  let transactions = 0, writers = 0, statements = 0;
  for (const line of log.split("\n")) {
    const match = /^fsync-v\d+ (\d+) LOG:\s+(?:statement|execute [^:]+):\s+(.+)$/i.exec(line);
    if (!match) continue;
    const [,pid,sql] = match;
    if (/^(BEGIN|START TRANSACTION)\b/i.test(sql)) {
      active.add(pid);
      transactions++;
      if (!/\bREAD ONLY\b/i.test(sql)) writers++;
    } else if (/^(COMMIT|ROLLBACK)\b/i.test(sql)) {
      active.delete(pid);
    } else {
      statements++;
      // A statement outside an explicit transaction still costs
      // a transaction. Track connections separately under load.
      if (!active.has(pid)) {
        transactions++;
        if (!/^SELECT\b/i.test(sql)) writers++;
      }
    }
  }
  return {transactions,writers,statements};
}
