import { observable, WebUIElement } from "@microsoft/webui-framework";

export type MessageSide = "request" | "response";

export class MessageSideSwitch extends WebUIElement {
  @observable selectedSide: MessageSide = "response";

  select(side: MessageSide): void {
    this.$emit("message-side-change", side);
  }
}

MessageSideSwitch.define("message-side-switch");
