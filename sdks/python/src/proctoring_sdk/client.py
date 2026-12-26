import asyncio
import json
from collections.abc import AsyncIterator, Callable
from typing import Any, AsyncContextManager, Literal, Protocol
from urllib.parse import quote, urlencode, urlsplit, urlunsplit

import httpx
from pydantic import BaseModel, ConfigDict, Field, ValidationError

from .generated.openapi_models import EvidenceIntegrityVerification, RecoveryPage, ReviewWindow


def _validate_relay_base(value: str) -> str:
    parsed = urlsplit(value)
    host = parsed.hostname or ""
    local_http = parsed.scheme == "http" and host in {"localhost", "127.0.0.1", "::1"}
    if ((parsed.scheme != "https" and not local_http) or parsed.username or parsed.password
            or parsed.query or parsed.fragment or not host):
        raise ValueError("API relay base URL must use HTTPS and contain no credentials, query, or fragment")
    return value.rstrip("/")


class Contract(BaseModel):
    model_config = ConfigDict(extra="forbid", frozen=True)


class Admission(Contract):
    session_id: str
    credential: str
    recording_deadline: int
    upload_deadline: int
    capture_policy_version: int


class Session(Contract):
    session_id: str
    status: Literal["admitted", "recording", "uploading", "completed", "revoked"]
    revision: int
    capture_status: Literal["pending", "recording", "complete", "failed"]
    storage_status: Literal["pending", "complete"]
    media_validation_status: Literal["pending", "complete", "failed"]
    review_status: Literal["pending", "in_review", "complete"]


LiveMediaSource = Literal["screen_share", "microphone", "camera", "system_audio"]


class LiveMediaPolicy(Contract):
    version: int = Field(gt=0)
    required: bool = False
    allowed_sources: list[LiveMediaSource]


class LiveMediaConsentRequest(Contract):
    source: LiveMediaSource
    policy_version: int = Field(gt=0)


class LiveMediaConsentReceipt(Contract):
    session_id: str
    source: LiveMediaSource
    policy_version: int = Field(gt=0)
    accepted_at_ms: int = Field(gt=0)


class DevicePolicy(Contract):
    require_camera: bool = Field(default=True, strict=True)
    require_microphone: bool = Field(default=True, strict=True)
    strict: bool = Field(default=True, strict=True)


class RecoveryPolicy(Contract):
    face_presence: bool = Field(default=False, strict=True)
    screen_ocr: bool = Field(default=False, strict=True)


class SessionCapabilities(Contract):
    recovery_policy: RecoveryPolicy = Field(default_factory=RecoveryPolicy)
    device_policy: DevicePolicy = Field(default_factory=DevicePolicy)
    session_id: str
    media_profile: Literal["fmp4-v1"] | None = None
    allowed_operations: list[str]
    capture_policy_version: int
    recording_deadline: int
    upload_deadline: int
    retention_deadline: int
    process_risk_policy: dict[str, Any] | None = None
    live_media_policy: LiveMediaPolicy


class SessionEvent(Contract):
    sequence: int = Field(gt=0)
    kind: str = Field(min_length=1, max_length=96)
    occurred_at_ms: int = Field(gt=0)
    payload: dict[str, Any]


class EvidenceRegistration(Contract):
    object_id: str
    source_id: str = Field(min_length=1, max_length=128)
    segment_index: int = Field(ge=0)
    started_at_ms: int = Field(gt=0)
    ended_at_ms: int = Field(gt=0)
    size_bytes: int = Field(gt=0, le=5 * 1024**3)
    content_type: str
    media_profile: Literal["fmp4-v1"] | None = None
    sha256: str = Field(pattern=r"^[0-9a-f]{64}$")
    content_md5: str


class EvidenceUpload(Contract):
    object_id: str
    state: Literal["uploading", "verified"]
    upload_url: str | None = None
    expires_at: int | None = None
    required_headers: dict[str, str]

    integrity_verification: EvidenceIntegrityVerification | None = None


class EvidenceReceipt(Contract):
    object_id: str
    state: Literal["verified"]
    size_bytes: int
    sha256: str
    verified_at: int | None
    media_validation_status: Literal["pending", "valid", "invalid", "unavailable"]
    review_status: Literal["pending", "in_review", "complete"]

    integrity_verification: EvidenceIntegrityVerification | None = None


class MultipartPart(Contract):
    part_number: int
    size_bytes: int
    etag: str


class MultipartStatus(Contract):
    object_id: str
    state: Literal["active", "completing", "completed"]
    part_size_bytes: int
    expected_parts: int
    parts: list[MultipartPart]


class MultipartPartUpload(Contract):
    object_id: str
    part_number: int
    size_bytes: int
    upload_url: str
    expires_at: int
    required_headers: dict[str, str]


class MultipartPartReceipt(Contract):
    part_number: int
    size_bytes: int


class CoverageRange(Contract):
    source_id: str = Field(min_length=1, max_length=128)
    started_at_ms: int = Field(gt=0)
    ended_at_ms: int = Field(gt=0)
    state: Literal["captured", "pending", "gap", "unavailable"]


class ManifestCoverageRange(Contract):
    source_id: str = Field(min_length=1, max_length=128)
    started_at_ms: int = Field(gt=0)
    ended_at_ms: int = Field(gt=0)
    state: Literal["captured", "gap", "unavailable"]


class SessionManifest(Contract):
    manifest_id: str
    expected_object_ids: list[str] = Field(max_length=100_000)
    coverage: list[ManifestCoverageRange] = Field(min_length=1, max_length=100_000)
    final_event_sequence: int = Field(ge=0)


class ManifestReceipt(Contract):
    manifest_id: str
    object_count: int = Field(ge=0)
    manifest_sha256: str = Field(pattern=r"^[0-9a-f]{64}$")
    capture_status: Literal["complete"]
    storage_status: Literal["complete"]
    media_validation_status: Literal["pending", "complete", "failed"]
    review_status: Literal["pending", "in_review", "complete"]
    completed_at: int


class ReviewAnnotationCreate(Contract):
    annotation_id: str
    at_ms: int = Field(ge=0)
    ended_at_ms: int | None = Field(default=None, ge=0)
    text: str = Field(min_length=1, max_length=2000)


class ReviewAnnotation(ReviewAnnotationCreate):
    session_id: str
    sequence: int = Field(ge=1)
    created_at: int


class ReviewAnnotationPage(Contract):
    items: list[ReviewAnnotation]
    next_sequence: int | None


class PlaybackItem(Contract):
    object_id: str
    source_id: str
    segment_index: int
    started_at_ms: int
    ended_at_ms: int
    size_bytes: int
    content_type: str
    media_profile: Literal["fmp4-v1"] | None = None
    sha256: str
    media_validation_status: Literal["pending", "valid", "invalid", "unavailable"]
    url: str | None = None
    expires_at: int | None = None

    integrity_verification: EvidenceIntegrityVerification | None = None


class PlaybackPage(Contract):
    items: list[PlaybackItem]
    next_object_id: str | None


class CoveragePage(Contract):
    items: list[CoverageRange]
    next_index: int | None


class RetentionStatus(Contract):
    session_id: str
    retention_deadline: int
    retained_deleted_at: int | None
    objects_remaining: int


class AuditEvent(Contract):
    cursor: int
    session_id: str
    actor_subject: str
    action: str
    details: dict[str, Any]
    created_at: int


class AuditPage(Contract):
    items: list[AuditEvent]
    next_cursor: int


class ChangeEvent(Contract):
    cursor: int = Field(gt=0)
    session_id: str
    revision: int = Field(gt=0)
    event_type: str = Field(min_length=1, max_length=96)
    payload: dict[str, Any]


class ChangePage(Contract):
    collection_id: str
    items: list[ChangeEvent]
    next_cursor: int = Field(ge=0)


class WebSocketMessages(Protocol):
    def __aiter__(self) -> AsyncIterator[str | bytes]: ...


WebSocketConnector = Callable[
    [str, dict[str, str]], AsyncContextManager[WebSocketMessages]
]


class LiveLeaseGrant(Contract):
    lease_id: str
    session_id: str
    role: Literal["viewer", "publisher"]
    publish_sources: list[Literal["camera", "microphone", "screen_share", "screen_share_audio"]]
    room: str
    participant_identity: str
    livekit_url: str
    token: str
    expires_at: int
    token_expires_at: int


class AnalysisProvenance(Contract):
    component_id: str = Field(min_length=1, max_length=128)
    component_version: str = Field(min_length=1, max_length=128)
    model_id: str | None = None
    model_version: str | None = None
    model_sha256: str | None = Field(default=None, pattern=r"^[0-9a-f]{64}$")
    config_sha256: str | None = Field(default=None, pattern=r"^[0-9a-f]{64}$")


class TranscriptSegmentCreate(Contract):
    transcript_id: str
    source_id: str = Field(min_length=1, max_length=128)
    started_at_ms: int = Field(ge=0)
    ended_at_ms: int = Field(ge=0)
    text: str
    language: str | None = Field(default=None, min_length=1, max_length=32)
    status: Literal["complete", "partial", "unavailable", "failed"]
    provenance: AnalysisProvenance


class TranscriptSegment(TranscriptSegmentCreate):
    session_id: str
    sequence: int
    created_at: int


class TranscriptPage(Contract):
    items: list[TranscriptSegment]
    next_sequence: int | None


class AutomatedFindingCreate(Contract):
    finding_id: str
    source_id: str = Field(min_length=1, max_length=128)
    started_at_ms: int = Field(ge=0)
    ended_at_ms: int = Field(ge=0)
    finding_type: str | None = Field(default=None, min_length=1, max_length=96)
    severity: Literal["info", "low", "medium", "high", "critical"] | None = None
    summary: str = Field(min_length=1, max_length=2000)
    details: Any
    status: Literal["detected", "not_detected", "unavailable", "failed"]
    provenance: AnalysisProvenance


class AutomatedFinding(AutomatedFindingCreate):
    session_id: str
    sequence: int
    created_at: int


class AutomatedFindingPage(Contract):
    items: list[AutomatedFinding]
    next_sequence: int | None


class ReviewTechnicalEvent(Contract):
    sequence: int = Field(gt=0)
    kind: Literal[
        "capture.started", "capture.stopped", "capture.interrupted", "capture.deadline_reached",
        "capture.source_started", "capture.source_state", "capture.source_failure",
        "capture.source_unavailable", "capture.coverage_gap", "analysis.capacity", "analysis.input_activity",
        "analysis.process_risk", "analysis.audio_level", "analysis.ocr_overload",
        "analysis.ocr", "analysis.gaze", "analysis.face_presence",
    ]
    occurred_at_ms: int
    source_id: str | None = None
    state: str | None = None
    summary: str
    details: dict[str, Any]


class ReviewTechnicalEventPage(Contract):
    items: list[ReviewTechnicalEvent]
    next_sequence: int | None


class ProctoringError(RuntimeError):
    def __init__(self, status: int, code: str, message: str):
        super().__init__(message)
        self.status, self.code = status, code


class ProctoringClient:
    def __init__(self, base_url: str, host_token: str, *, timeout: float = 10.0,
                 upload_transport: Literal["direct", "api_relay"] = "direct",
                 relay_base_url: str | None = None):
        self.root = base_url.rstrip("/") + "/v1"
        if (upload_transport == "api_relay") != bool(relay_base_url):
            raise ValueError("API relay requires an explicit relay_base_url and cannot be configured in direct mode")
        if upload_transport == "api_relay":
            self.relay_root = _validate_relay_base(relay_base_url or "")
        else:
            self.relay_root = self.root
        self.upload_transport = upload_transport
        self.host_token = host_token
        self.http = httpx.AsyncClient(timeout=timeout)

    async def _request(
        self, method: str, path: str, token: str, body: Any = None, *, headers: dict[str, str] | None = None
    ) -> Any:
        response = await self.http.request(
            method, self.root + path, headers={"Authorization": f"Bearer {token}", **(headers or {})}, json=body
        )
        if not response.is_success:
            try:
                error = response.json()
            except ValueError:
                error = {}
            raise ProctoringError(response.status_code, error.get("code", "request_failed"), error.get("message", "Proctoring request failed"))
        return response.json() if response.content else None

    @staticmethod
    def _raise_response(response: httpx.Response, default_code: str, default_message: str) -> None:
        try:
            error = response.json()
        except ValueError:
            error = {}
        raise ProctoringError(response.status_code, error.get("code", default_code),
                              error.get("message", default_message))

    async def admit(
        self, entitlement_id: str, idempotency_key: str, *, supports_required_live_viewing: bool = False
    ) -> Admission:
        return Admission.model_validate(await self._request(
            "POST", "/sessions/admit", self.host_token,
            {"entitlement_id": entitlement_id, "idempotency_key": idempotency_key},
            headers={"x-proctoring-live-policy": "1"} if supports_required_live_viewing else None,
        ))

    async def session(self, session_id: str, credential: str) -> Session:
        return Session.model_validate(await self._request("GET", f"/sessions/{quote(session_id, safe='')}", credential))

    async def capabilities(
        self, session_id: str, credential: str, *, media_profile: Literal["fmp4-v1"] | None = None
    ) -> SessionCapabilities:
        path = f"/sessions/{quote(session_id, safe='')}/capabilities"
        if media_profile is not None:
            path += "?" + urlencode({"media_profile": media_profile})
        result = await self._request("GET", path, credential)
        return SessionCapabilities.model_validate(result)

    async def acquire_live_viewer(self, session_id: str, lease_id: str) -> LiveLeaseGrant:
        result = await self._request("POST", f"/sessions/{quote(session_id, safe='')}/live-view/leases",
                                     self.host_token, {"lease_id": lease_id})
        return LiveLeaseGrant.model_validate(result)

    async def renew_live_viewer(self, session_id: str, lease_id: str) -> LiveLeaseGrant:
        result = await self._request("POST", f"/sessions/{quote(session_id, safe='')}/live-view/leases/"
                                     f"{quote(lease_id, safe='')}/renew", self.host_token)
        return LiveLeaseGrant.model_validate(result)

    async def release_live_viewer(self, session_id: str, lease_id: str) -> None:
        await self._request("DELETE", f"/sessions/{quote(session_id, safe='')}/live-view/leases/"
                            f"{quote(lease_id, safe='')}", self.host_token)

    async def acquire_live_publisher(self, session_id: str, lease_id: str,
                                     credential: str) -> LiveLeaseGrant:
        result = await self._request("POST", f"/sessions/{quote(session_id, safe='')}/live-view/publisher",
                                     credential, {"lease_id": lease_id})
        return LiveLeaseGrant.model_validate(result)

    async def consent_live_media_source(self, session_id: str, credential: str,
                                        consent: LiveMediaConsentRequest) -> LiveMediaConsentReceipt:
        result = await self._request("POST", f"/sessions/{quote(session_id, safe='')}/live-view/consents",
                                     credential, consent.model_dump())
        return LiveMediaConsentReceipt.model_validate(result)

    async def revoke_live_media_consent(self, session_id: str, source: LiveMediaSource,
                                        credential: str) -> None:
        await self._request("DELETE", f"/sessions/{quote(session_id, safe='')}/live-view/consents/"
                            f"{quote(source, safe='')}", credential)

    async def renew_live_publisher(self, session_id: str, lease_id: str,
                                   credential: str) -> LiveLeaseGrant:
        result = await self._request("POST", f"/sessions/{quote(session_id, safe='')}/live-view/publisher/"
                                     f"{quote(lease_id, safe='')}/renew", credential)
        return LiveLeaseGrant.model_validate(result)

    async def release_live_publisher(self, session_id: str, lease_id: str,
                                     credential: str) -> None:
        await self._request("DELETE", f"/sessions/{quote(session_id, safe='')}/live-view/publisher/"
                            f"{quote(lease_id, safe='')}", credential)

    async def create_transcript(self, session_id: str,
                                segment: TranscriptSegmentCreate) -> TranscriptSegment:
        result = await self._request("POST", f"/sessions/{quote(session_id, safe='')}/analysis/transcripts",
                                     self.host_token, segment.model_dump())
        return TranscriptSegment.model_validate(result)

    async def transcripts(self, session_id: str, after_sequence: int = 0,
                          limit: int = 100) -> TranscriptPage:
        if after_sequence < 0 or not 1 <= limit <= 500:
            raise ValueError("invalid transcript cursor or page size")
        result = await self._request("GET", f"/sessions/{quote(session_id, safe='')}/analysis/transcripts"
                                     f"?after_sequence={after_sequence}&limit={limit}", self.host_token)
        return TranscriptPage.model_validate(result)

    async def create_finding(self, session_id: str,
                             finding: AutomatedFindingCreate) -> AutomatedFinding:
        result = await self._request("POST", f"/sessions/{quote(session_id, safe='')}/analysis/findings",
                                     self.host_token, finding.model_dump())
        return AutomatedFinding.model_validate(result)

    async def findings(self, session_id: str, after_sequence: int = 0,
                       limit: int = 100) -> AutomatedFindingPage:
        if after_sequence < 0 or not 1 <= limit <= 500:
            raise ValueError("invalid finding cursor or page size")
        result = await self._request("GET", f"/sessions/{quote(session_id, safe='')}/analysis/findings"
                                     f"?after_sequence={after_sequence}&limit={limit}", self.host_token)
        return AutomatedFindingPage.model_validate(result)

    async def review_window(self, session_id: str, start_ms: int, end_ms: int,
                            source_id: str | None = None) -> ReviewWindow:
        if start_ms < 0 or not 0 < end_ms - start_ms <= 300_000:
            raise ValueError("invalid review interval")
        params = {"start_ms": start_ms, "end_ms": end_ms}
        query = urlencode(params) + ("&" + urlencode({"source_id": source_id}) if source_id else "")
        data = await self._request("GET", f"/sessions/{quote(session_id, safe='')}/review/window?{query}", self.host_token)
        return ReviewWindow.model_validate(data)

    async def recovery(self, session_id: str, start_ms: int, end_ms: int, after_id: int = 0) -> RecoveryPage:
        if after_id < 0 or start_ms < 0 or not 0 < end_ms - start_ms <= 3_600_000:
            raise ValueError("invalid recovery interval or cursor")
        query = urlencode({"start_ms": start_ms, "end_ms": end_ms, "after_id": after_id})
        data = await self._request("GET", f"/sessions/{quote(session_id, safe='')}/analysis/recovery?{query}", self.host_token)
        return RecoveryPage.model_validate(data)

    async def technical_events(self, session_id: str, after_sequence: int = 0,
                               limit: int = 100) -> ReviewTechnicalEventPage:
        if after_sequence < 0 or not 1 <= limit <= 500:
            raise ValueError("invalid technical-event cursor or page size")
        result = await self._request("GET", f"/sessions/{quote(session_id, safe='')}/analysis/events"
                                     f"?after_sequence={after_sequence}&limit={limit}", self.host_token)
        return ReviewTechnicalEventPage.model_validate(result)

    async def append_events(self, session_id: str, credential: str, events: list[SessionEvent]) -> int:
        result = await self._request("POST", f"/sessions/{quote(session_id, safe='')}/events", credential,
                                     {"events": [event.model_dump() for event in events]})
        return int(result["acknowledged_sequence"])

    async def register_evidence(self, session_id: str, credential: str, manifest: EvidenceRegistration) -> EvidenceUpload:
        query = "?transport=api_relay" if self.upload_transport == "api_relay" else ""
        result = await self._request("POST", f"/sessions/{quote(session_id, safe='')}/evidence{query}", credential,
                                     manifest.model_dump(exclude_none=True))
        return EvidenceUpload.model_validate(result)

    async def upload_evidence(self, session_id: str, credential: str, manifest: EvidenceRegistration,
                              path: str) -> EvidenceReceipt:
        if self.upload_transport == "api_relay" and manifest.size_bytes > 8 * 1024 * 1024:
            raise ProctoringError(400, "multipart_required", "API relay single-object uploads are limited to 8 MiB; use multipart upload")
        upload = await self.register_evidence(session_id, credential, manifest)
        if upload.state != "verified":
            if self.upload_transport == "api_relay":
                def read_evidence() -> bytes:
                    with open(path, "rb") as evidence:
                        return evidence.read()

                content = await asyncio.to_thread(read_evidence)
                if len(content) != manifest.size_bytes:
                    raise ProctoringError(422, "integrity_error", "Local evidence size differs from its registration")
                url = f"{self.relay_root}/sessions/{quote(session_id, safe='')}/evidence/{quote(manifest.object_id, safe='')}/relay"
                response = await self.http.put(url, headers={"Authorization": f"Bearer {credential}"}, content=content)
                if not response.is_success:
                    self._raise_response(response, "upload_relay_failed", "API relay did not accept the evidence bytes")
            else:
                if not upload.upload_url:
                    raise ProctoringError(502, "invalid_upload_grant", "Server omitted the scoped upload URL")
                with open(path, "rb") as evidence:
                    async def chunks():
                        while chunk := await asyncio.to_thread(evidence.read, 8 * 1024 * 1024):
                            yield chunk

                    response = await self.http.put(upload.upload_url, headers=upload.required_headers, content=chunks())
                if not response.is_success:
                    raise ProctoringError(response.status_code, "object_upload_failed", "Object storage did not accept the evidence bytes")
        result = await self._request("POST", f"/sessions/{quote(session_id, safe='')}/evidence/"
                                     f"{quote(manifest.object_id, safe='')}/complete", credential,
                                     {"sha256": manifest.sha256})
        return EvidenceReceipt.model_validate(result)

    async def start_multipart(self, session_id: str, object_id: str, credential: str) -> MultipartStatus:
        result = await self._request("POST", f"/sessions/{quote(session_id, safe='')}/evidence/{quote(object_id, safe='')}/multipart", credential, {})
        return MultipartStatus.model_validate(result)

    async def multipart_parts(self, session_id: str, object_id: str, credential: str) -> MultipartStatus:
        result = await self._request("GET", f"/sessions/{quote(session_id, safe='')}/evidence/{quote(object_id, safe='')}/multipart", credential)
        return MultipartStatus.model_validate(result)

    async def sign_multipart_part(self, session_id: str, object_id: str, credential: str,
                                  part_number: int, content_md5: str) -> MultipartPartUpload:
        result = await self._request("POST", f"/sessions/{quote(session_id, safe='')}/evidence/{quote(object_id, safe='')}/multipart/parts", credential,
                                     {"part_number": part_number, "content_md5": content_md5})
        return MultipartPartUpload.model_validate(result)

    async def upload_multipart_part(self, session_id: str, object_id: str, credential: str,
                                    part_number: int, content_md5: str, content: bytes) -> MultipartPartReceipt:
        if self.upload_transport == "api_relay":
            url = f"{self.relay_root}/sessions/{quote(session_id, safe='')}/evidence/{quote(object_id, safe='')}/multipart/parts/{part_number}/relay"
            response = await self.http.put(url, headers={"Authorization": f"Bearer {credential}", "Content-MD5": content_md5}, content=content)
            if not response.is_success:
                self._raise_response(response, "multipart_part_failed", "API relay did not accept the multipart part")
            return MultipartPartReceipt(part_number=part_number, size_bytes=len(content))
        grant = await self.sign_multipart_part(session_id, object_id, credential, part_number, content_md5)
        response = await self.http.put(grant.upload_url, headers=grant.required_headers, content=content)
        if not response.is_success:
            raise ProctoringError(response.status_code, "multipart_part_failed", "Object storage did not accept the multipart part")
        return MultipartPartReceipt(part_number=part_number, size_bytes=grant.size_bytes)

    async def complete_multipart(self, session_id: str, object_id: str, credential: str, sha256: str) -> EvidenceReceipt:
        result = await self._request("POST", f"/sessions/{quote(session_id, safe='')}/evidence/{quote(object_id, safe='')}/multipart/complete", credential,
                                     {"sha256": sha256})
        return EvidenceReceipt.model_validate(result)

    async def abort_multipart(self, session_id: str, object_id: str, credential: str) -> None:
        await self._request("DELETE", f"/sessions/{quote(session_id, safe='')}/evidence/{quote(object_id, safe='')}/multipart", credential)

    async def complete_manifest(self, session_id: str, credential: str, manifest: SessionManifest) -> ManifestReceipt:
        result = await self._request("POST", f"/sessions/{quote(session_id, safe='')}/manifest/complete", credential,
                                     manifest.model_dump())
        return ManifestReceipt.model_validate(result)

    async def create_annotation(self, session_id: str, annotation: ReviewAnnotationCreate) -> ReviewAnnotation:
        result = await self._request("POST", f"/sessions/{quote(session_id, safe='')}/annotations", self.host_token,
                                     annotation.model_dump())
        return ReviewAnnotation.model_validate(result)

    async def annotations(self, session_id: str, after_sequence: int = 0, limit: int = 100) -> ReviewAnnotationPage:
        if after_sequence < 0 or not 1 <= limit <= 500:
            raise ValueError("invalid annotation cursor or page size")
        result = await self._request("GET", f"/sessions/{quote(session_id, safe='')}/annotations?after_sequence={after_sequence}&limit={limit}", self.host_token)
        return ReviewAnnotationPage.model_validate(result)

    async def playback(self, session_id: str, after_object_id: str | None = None, limit: int = 100) -> PlaybackPage:
        if not 1 <= limit <= 100:
            raise ValueError("invalid playback page size")
        cursor = f"&after_object_id={quote(after_object_id, safe='')}" if after_object_id else ""
        result = await self._request("GET", f"/sessions/{quote(session_id, safe='')}/playback?limit={limit}{cursor}", self.host_token)
        return PlaybackPage.model_validate(result)

    async def coverage(self, session_id: str, after_index: int = 0, limit: int = 100) -> CoveragePage:
        if after_index < 0 or not 1 <= limit <= 500:
            raise ValueError("invalid coverage cursor or page size")
        result = await self._request("GET", f"/sessions/{quote(session_id, safe='')}/coverage?after_index={after_index}&limit={limit}", self.host_token)
        return CoveragePage.model_validate(result)

    async def retention(self, session_id: str) -> RetentionStatus:
        result = await self._request("GET", f"/sessions/{quote(session_id, safe='')}/retention", self.host_token)
        return RetentionStatus.model_validate(result)

    async def audit(self, session_id: str, after: int = 0, limit: int = 100) -> AuditPage:
        if after < 0 or not 1 <= limit <= 500:
            raise ValueError("invalid audit cursor or page size")
        result = await self._request("GET", f"/audit?session_id={quote(session_id, safe='')}&after={after}&limit={limit}", self.host_token)
        return AuditPage.model_validate(result)

    async def revoke(self, session_id: str, reason: str) -> None:
        await self._request("POST", f"/sessions/{quote(session_id, safe='')}/revoke", self.host_token, {"reason": reason})

    async def changes(self, collection_id: str, after: int = 0, limit: int = 100) -> ChangePage:
        if after < 0 or not 1 <= limit <= 500:
            raise ValueError("invalid change-feed cursor or page size")
        result = await self._request("GET", f"/changes?collection_id={quote(collection_id, safe='')}&after={after}&limit={limit}", self.host_token)
        return self._validated_change_page(result, collection_id, after, limit)

    @staticmethod
    def _validated_change_page(result: Any, collection_id: str, after: int, limit: int) -> ChangePage:
        try:
            page = ChangePage.model_validate(result)
        except ValidationError as error:
            raise ProctoringError(502, "invalid_change_page", "Change feed returned an invalid page shape") from error
        if (page.collection_id != collection_id or page.next_cursor < after
                or len(page.items) > limit or (not page.items and page.next_cursor != after)):
            raise ProctoringError(502, "invalid_change_page", "Change feed returned an invalid cursor page")
        cursor = after
        for event in page.items:
            if event.cursor <= cursor or event.cursor > page.next_cursor:
                raise ProctoringError(502, "invalid_change_page", "Change feed returned an invalid event cursor")
            cursor = event.cursor
        return page

    async def watch_changes(
        self,
        collection_id: str,
        connect: WebSocketConnector,
        *,
        after: int = 0,
        limit: int = 100,
    ) -> AsyncIterator[ChangePage]:
        """Yield best-effort WebSocket pages; the caller owns the durable cursor.

        `connect` must return an async context manager for a WebSocket client
        that sends the supplied Authorization header during the handshake. The
        SDK intentionally does not add a WebSocket dependency. On disconnect,
        reconnect with the caller's last committed cursor and recover using
        `changes()` before relying on later notifications.
        """
        if after < 0 or not 1 <= limit <= 100:
            raise ValueError("invalid change-feed cursor or WebSocket page size")
        parts = urlsplit(self.root + "/changes/ws")
        scheme = {"http": "ws", "https": "wss"}.get(parts.scheme)
        if scheme is None:
            raise ValueError("WebSocket change feed requires an http(s) API URL")
        url = urlunsplit((
            scheme,
            parts.netloc,
            parts.path,
            urlencode({"collection_id": collection_id, "after": after, "limit": limit}),
            "",
        ))
        headers = {"Authorization": f"Bearer {self.host_token}"}
        cursor = after
        async with connect(url, headers) as websocket:
            async for raw in websocket:
                try:
                    text = raw.decode("utf-8") if isinstance(raw, bytes) else raw
                    page = self._validated_change_page(json.loads(text), collection_id, cursor, limit)
                    if not page.items:
                        raise ProctoringError(502, "invalid_change_page", "Change notification page must contain events")
                    cursor = page.next_cursor
                    yield page
                except (UnicodeDecodeError, json.JSONDecodeError, ValueError) as error:
                    raise ProctoringError(502, "invalid_change_notification", "Change notification was not valid JSON") from error

    async def aclose(self) -> None:
        await self.http.aclose()
