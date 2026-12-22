import { mount } from "svelte";
import "./base.css";

const target = document.getElementById("root")!;
if (/^\/admin\/?$/.test(location.pathname)) {
  document.title = "Sync admin";
  const {default: Admin} = await import("./admin/Admin.svelte");
  mount(Admin,{target});
} else {
  await import("./drive.css");
  const {default: App} = await import("./App.svelte");
  mount(App,{target});
}
