/** What a page needs to open the user's sign-in request. `beginEnrollment` gives it. */
export interface EnrollmentInfo {
  /** The App ID. */
  readonly appId: string;
  /** The Homeserver capabilities to ask for at the sign-in. */
  readonly capabilities: string;
}

/** The signed app request to deliver with the sign-in. `prepareEnrollment` gives it. */
export interface EnrollmentRequest {
  /** The App ID. */
  readonly appId: string;
  /** The hash of the signed request, which the approval names. */
  readonly requestHash: string;
  /** The bytes of the signed request. */
  readonly signedRequest: string;
}
