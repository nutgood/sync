import { mount } from "svelte";
import "./base.css";

const target = document.getElementById("root")!;
const help = document.getElementById("slow-start")!;
// Reloading from here resumes a shared link, invitation or sign-in response.
const path=location.href;
const returning=location.pathname==="/admin/oidc/callback";
const admin=import.meta.env.MODE === "admin" || (import.meta.env.MODE !== "drive" &&
  (returning || /^\/admin\/?$/.test(location.pathname)));

async function open() {
  if (admin) {
    const callback=returning?new URLSearchParams(location.search):undefined;
    if (returning) history.replaceState(null,"","/admin/");
    document.title = "Sync admin";
    const {default: Admin} = await import("./admin/Admin.svelte");
    return () => mount(Admin,{target,props:{callback}});
  }
  await import("./drive.css");
  const {default: App} = await import("./App.svelte");
  return () => mount(App,{target});
}

// This runs when a file is missing, so it uses only what the page already has.
function failed() {
  const name=admin ? "Sync admin" : "Drive";
  const button=document.createElement("button");
  button.className="button primary wide";
  button.textContent="Reload "+name;
  button.onclick=()=>{
    history.replaceState(null,"",path);
    location.reload();
  };
  help.querySelector("h1")!.textContent=name+" couldn’t start";
  help.querySelector("p")!.textContent="It may have been updated while this page was loading. Check your connection, then reload.";
  help.append(button);
  help.classList.add("failed");
}

// Nothing is open yet, but the user still decides when to try again. A host
// that is halfway through an update could otherwise reload the page forever.
const start = await open().catch(() => undefined);
if (start) {
  help.remove();
  start();
} else failed();
