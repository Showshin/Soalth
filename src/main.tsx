import "@fontsource-variable/geist";
import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import DisplayWindow from "./components/DisplayWindow";
import "./App.css";

const isDisplayWindow =
  new URLSearchParams(window.location.search).get("window") === "display";

ReactDOM.createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    {isDisplayWindow ? <DisplayWindow /> : <App />}
  </React.StrictMode>,
);
