import { observable, WebUIElement } from "@microsoft/webui-framework";
import {
  messageChanges,
  type PausedMessage,
  type PausedMessageDraft,
} from "../paused-exchange/draft.js";
import {
  reviewBreakpointDraft,
  type BreakpointDraftReview,
  type BreakpointDraftReviewOptions,
} from "./review.js";

export interface BreakpointDraftReviewInput extends BreakpointDraftReviewOptions {
  message: PausedMessage;
  draft: PausedMessageDraft;
}

export class BreakpointDraftReviewElement extends WebUIElement {
  @observable reviewInput: BreakpointDraftReviewInput | null = null;
  @observable review: BreakpointDraftReview | null = null;
  @observable summary = "";
  reviewDetails?: HTMLDetailsElement;

  reviewInputChanged(previous?: BreakpointDraftReviewInput | null): void {
    const current = this.reviewInput?.message.correlation;
    const prior = previous?.message.correlation;
    if (
      this.reviewDetails &&
      (current?.controllerId !== prior?.controllerId || current?.decisionId !== prior?.decisionId)
    ) {
      this.reviewDetails.open = false;
    }
    this.updateReview();
  }
  reviewToggled(): void {
    this.updateReview();
  }

  private updateReview(): void {
    const input = this.reviewInput;
    if (!input) {
      this.summary = "";
      this.review = null;
      return;
    }
    const { message, draft, local } = input;
    const changes = local
      ? []
      : messageChanges(
          draft,
          message.original,
          message.detail.phase.endsWith("-body") ? message.detail.contentType : undefined,
        );
    this.summary = local
      ? "Review local response"
      : changes.length
        ? `Review draft changes · ${changes.join(", ")}`
        : draft.pauseResponse
          ? "Review before continuing"
          : "";
    this.review =
      this.reviewDetails?.open && this.summary
        ? reviewBreakpointDraft(message, draft, input)
        : null;
  }
}

BreakpointDraftReviewElement.define("breakpoint-draft-review");
