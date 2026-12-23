import { mount } from "svelte";
import "./base.css";

const target = document.getElementById("root")!;
const returning=location.pathname==="/admin/oidc/callback";
if (import.meta.env.MODE === "admin" || (import.meta.env.MODE !== "drive" &&
    (returning || /^\/admin\/?$/.test(location.pathname)))) {
  const callback=returning?new URLSearchParams(location.search):undefined;
  if (returning) history.replaceState(null,"","/admin/");
  document.title = "Sync admin";
  const {default: Admin} = await import("./admin/Admin.svelte");
  mount(Admin,{target,props:{callback}});
} else {
  await import("./drive.css");
  const {default: App} = await import("./App.svelte");
  mount(App,{target});
}
