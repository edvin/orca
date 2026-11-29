import { render } from "solid-js/web";
import "./styles.css";
import App from "./App";
import { installEscapeHandling } from "./lib/closeOnEscape";
import { initLanguage } from "./lib/i18n";
import { syncTrayLabels } from "./lib/trayLabels";

installEscapeHandling();
// Load the chosen language first, so the first paint is already in it.
initLanguage().finally(() => {
  render(() => <App />, document.getElementById("root")!);
  syncTrayLabels();
});
