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
          const sql = readFileSync(log).subarray(start).toString().split("\n").flatMap(line=>{
            const match = /^fsync-v5 \d+ LOG:\s+(?:statement|execute [^:]+):\s+(.+)$/i.exec(line);
            return match ? [match[1]] : [];
          });
          const tx = sql.filter(q=>/^(BEGIN|START TRANSACTION)\b/i.test(q));
          const writes = tx.filter(q=>!/\bREAD ONLY\b/i.test(q));
          const statements = sql.filter(q=>!/^(BEGIN|START TRANSACTION|COMMIT|ROLLBACK)\b/i.test(q));
          return {transactions:tx.length,writers:writes.length,statements:statements.length};
        };
      }};
  } catch(error) {close(); throw error;}
}
