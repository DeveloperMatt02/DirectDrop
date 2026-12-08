// DTO mirror of app/main/src-tauri/src/dto.rs (GUI_ARCHITECTURE.md §2.3).
// Source of truth for the Tauri wire format is dto.rs: core types don't derive
// Serialize/Deserialize, only these DTOs cross invoke/events. Never import
// @martichou/core_lib here (stale bindings, ts-rs removed).
// The Rust test `dto_version_matches_ts` fails if DTO_VERSION diverges.
export const DTO_VERSION = 1;

/** Consent timeout, ms (PRODUCT.md: QSD_CONSENT_TIMEOUT default 60 s). */
export const QSD_CONSENT_TIMEOUT_MS = 60_000;

/** An outbound transfer waiting for the phone's Accept: handshake, SentIntroduction or
 *  WaitingForUserConsent. The PIN is checked on the phone; no Accept/Decline here. */
export function isOutboundWaiting(t: Pick<TransferDto, 'kind' | 'state'>): boolean {
	return t.kind === 'Outbound'
		&& (t.state === 'SentIntroduction' || t.state === 'WaitingForUserConsent' || HANDSHAKE_STATES.has(t.state));
}

let consentTimeout = QSD_CONSENT_TIMEOUT_MS;
/** Consent timeout in ms: the backend's (`QSD_CONSENT_TIMEOUT`) once the snapshot arrives. */
export function consentTimeoutMs(): number {
	return consentTimeout;
}
export function setConsentTimeoutMs(ms: number): void {
	if (Number.isFinite(ms) && ms > 0) consentTimeout = ms;
}

export const QSD_EVENTS = {
	transfer: 'qsd://transfer',
	endpoints: 'qsd://endpoints',
	visibility: 'qsd://visibility',
	blePresence: 'qsd://ble-presence',
} as const;

export const QSD_TRANSFER_EVENT = 'qsd://transfer';
export const QSD_ENDPOINTS_EVENT = 'qsd://endpoints';
export const QSD_VISIBILITY_EVENT = 'qsd://visibility';
export const QSD_BLE_PRESENCE_EVENT = 'qsd://ble-presence';

export type VisibilityDto = 'Visible' | 'Invisible' | 'Temporarily';
export type TransferKindDto = 'Inbound' | 'Outbound';
export type TransferActionDto = 'ConsentAccept' | 'ConsentDecline' | 'TransferCancel';
export type TransferStateDto =
	| 'Initial'
	| 'ReceivedConnectionRequest'
	| 'SentUkeyServerInit'
	| 'SentUkeyClientInit'
	| 'SentUkeyClientFinish'
	| 'SentPairedKeyEncryption'
	| 'ReceivedUkeyClientFinish'
	| 'SentConnectionResponse'
	| 'SentPairedKeyResult'
	| 'SentIntroduction'
	| 'ReceivedPairedKeyResult'
	| 'WaitingForUserConsent'
	| 'ReceivingFiles'
	| 'SendingFiles'
	| 'Disconnected'
	| 'Rejected'
	| 'Cancelled'
	| 'Finished';

export type PayloadKindDto = 'Files' | 'Text' | 'Url' | 'WiFi';

export interface RemoteDeviceDto {
	name: string;
	device_type: string;
}

export interface TransferMetadataDto {
	id: string;
	source: RemoteDeviceDto | null;
	pin_code: string | null;
	payload_kind: PayloadKindDto;
	payload_preview: string | null;
	files: string[] | null;
	text: string | null;
	url: string | null;
	wifi_ssid: string | null;
	total_bytes: number;
	ack_bytes: number;
}

/** Transfer link (from TransportInfo), slowest to fastest by measured speed. */
export type TransportMediumDto = 'Ble' | 'BleL2cap' | 'WifiLan' | 'WifiHotspot' | 'WifiDirect';

/** `reason`: stable code (helper_missing, link_start_failed, peer_join_failed, timeout,
 *  no_offer, peer_unsupported); `reason_text`: readable text from the core. */
export interface TransportDto {
	medium: TransportMediumDto;
	expected: TransportMediumDto;
	is_fallback: boolean;
	reason: string | null;
	reason_text: string | null;
}

/** Event qsd://transfer (from Message::Client). */
export interface TransferDto {
	id: string;
	kind: TransferKindDto;
	state: TransferStateDto;
	metadata: TransferMetadataDto | null;
	/** Additive: absent/null = link not known (the store keeps the latest one). */
	transport?: TransportDto | null;
}

/** Event qsd://endpoints (from EndpointInfo). */
export interface EndpointDto {
	id: string;
	fullname: string;
	name: string | null;
	ip: string | null;
	port: string | null;
	device_type: string | null;
	present: boolean;
}

/** Input qsd_send_lan. `addr` = `ip:port` from EndpointDto. */
export interface SendPayloadDto {
	id: string;
	name: string;
	addr: string;
	files: string[];
}

/** Input qsd_consent. */
export interface ConsentDto {
	id: string;
	action: TransferActionDto;
}

export interface BleReceiverDto {
	address: string;
	name: string | null;
	endpoint_id: string;
}

/** Input qsd_scan_ble (one-shot; timeout_s 3–30, default 30, settle fisso 3s). */
export interface ScanBleInput {
	name?: string | null;
	timeout_s?: number | null;
}

/** Input qsd_send_ble (receiver_id = token opaco `endpoint_hex-address`). */
export interface SendBleInput {
	receiver_id: string;
	files: string[];
	send_id?: string | null;
}

/**
 * Port of CLI receiver_label() (quickshare-direct.rs): nome o
 * `unnamed device <endpoint_id>` (qui l'id è già hex dal backend).
 */
export function bleReceiverLabel(r: Pick<BleReceiverDto, 'name' | 'endpoint_id'>): string {
	return r.name ?? `unnamed device ${r.endpoint_id}`;
}

export interface SnapshotDto {
	dto_version: number;
	visibility: VisibilityDto;
	device_name: string;
	download_path: string | null;
	port: number | null;
	discovery_running: boolean;
	/** Missing in older backends. */
	consent_timeout_s?: number;
}

/** Payload qsd://visibility. */
export interface VisibilityEvent {
	visibility: VisibilityDto;
}

/** Payload qsd://ble-presence (`at` = unix millis). */
export interface BlePresenceEvent {
	at: number;
}

export type GuiErrorCode = 'CORE' | 'VALIDATION' | 'NOT_RUNNING' | 'IO' | 'TIMEOUT';

export interface GuiError {
	code: GuiErrorCode | string;
	message: string;
}

/** UI-only extension: TransferDto + consent deadline / expiry flag. */
export interface TransferView extends TransferDto {
	ui: {
		consent_deadline: number | null;
		expired: boolean;
	};
}

/** Terminal states: after these the `id` may be dropped from the store. */
export const TERMINAL_STATES: ReadonlySet<TransferStateDto> = new Set([
	'Finished',
	'Rejected',
	'Cancelled',
	'Disconnected',
]);

export const ACTIVE_PROGRESS_STATES: ReadonlySet<TransferStateDto> = new Set([
	'SendingFiles',
	'ReceivingFiles',
]);

/** Handshake transients: compact "Connecting…" row, no actions (§4.2). */
export const HANDSHAKE_STATES: ReadonlySet<TransferStateDto> = new Set([
	'Initial',
	'ReceivedConnectionRequest',
	'SentUkeyServerInit',
	'SentUkeyClientInit',
	'SentUkeyClientFinish',
	'SentPairedKeyEncryption',
	'ReceivedUkeyClientFinish',
	'SentConnectionResponse',
	'SentPairedKeyResult',
	'ReceivedPairedKeyResult',
]);

const TRANSPORT_LABELS: Record<TransportMediumDto, string> = {
	Ble: 'Bluetooth',
	BleL2cap: 'Bluetooth',
	WifiLan: 'Wi-Fi LAN',
	WifiHotspot: 'Wi-Fi hotspot',
	WifiDirect: 'Wi-Fi Direct',
};

export function transportLabel(medium: TransportMediumDto): string {
	return TRANSPORT_LABELS[medium];
}

/** Fallback notice ("Transfer on Bluetooth: Wi-Fi Direct unavailable — …"), null if not a fallback. */
export function transportNotice(t: TransportDto | null | undefined): string | null {
	if (!t?.is_fallback) return null;
	const head = `Transfer on ${transportLabel(t.medium)}: ${transportLabel(t.expected)} unavailable`;
	return t.reason_text ? `${head} (${t.reason_text})` : head;
}

/** BLE scan results older than this are likely stale: a phone's random BLE address rotates. */
export const BLE_SCAN_MAX_AGE_MS = 20_000;

/** True when there is no scan yet or the last one is older than `BLE_SCAN_MAX_AGE_MS`. */
export function isBleScanStale(lastScanAt: number | null, now: number): boolean {
	return lastScanAt === null || now - lastScanAt > BLE_SCAN_MAX_AGE_MS;
}

/** Toast shown when a Bluetooth send ends without reaching the phone. */
export const BLE_SEND_FAILED_MESSAGE =
	'Bluetooth send failed. Keep the phone on its Receive screen and scan again, or use the same Wi-Fi.';

export function isTerminalState(state: TransferStateDto): boolean {
	return TERMINAL_STATES.has(state);
}

export function humanSize(bytes: number): string {
	if (!Number.isFinite(bytes) || bytes <= 0) return '0 B';
	const units = ['B', 'KB', 'MB', 'GB', 'TB'];
	let v = bytes;
	let i = 0;
	while (v >= 1024 && i < units.length - 1) {
		v /= 1024;
		i += 1;
	}
	return `${v >= 100 ? Math.round(v) : Math.round(v * 10) / 10} ${units[i]}`;
}

/**
 * Port of CLI describe() (quickshare-direct.rs): factual one-line payload summary.
 * Files: up to 2 names + count + size. Text/Url/WiFi: short label. No payload: size only.
 */
export function describeTransfer(meta: TransferMetadataDto | null): string {
	if (!meta) return '';
	const size = humanSize(meta.total_bytes);
	const files = meta.files ?? [];
	if (files.length > 0) {
		const names =
			files.length <= 3 ? files.join(', ') : `${files.length} files: ${files.slice(0, 2).join(', ')} and ${files.length - 2} more`;
		return `${names} (${size})`;
	}
	switch (meta.payload_kind) {
	case 'Text':
		return meta.payload_preview ? `Text: ${meta.payload_preview}` : 'Text';
	case 'Url':
		return meta.url ?? meta.payload_preview ?? 'Link';
	case 'WiFi':
		return meta.wifi_ssid ? `Wi-Fi network ${meta.wifi_ssid}` : 'Wi-Fi network';
	case 'Files':
	default:
		return size;
	}
}

/** Basename helper for file rows (keeps full path in title attr). */
export function baseName(path: string): string {
	const parts = path.split('/');
	return parts[parts.length - 1] || path;
}

/**
 * Send-side validation (PRODUCT.md §Capabilities): only regular files.
 * The dialog/drag layer only yields paths; folders can't be detected reliably
 * from the browser, so the backend rejects them with VALIDATION — but we fail
 * fast on obvious cases (empty selection, trailing slash = directory pick).
 */
export function validateSendFiles(files: string[]): { ok: boolean; error?: string } {
	if (files.length === 0) return { ok: false, error: 'No files selected' };
	const dirs = files.filter((f) => f.endsWith('/'));
	if (dirs.length > 0) return { ok: false, error: `${dirs[0]}: not a regular file (folders aren't supported)` };
	return { ok: true };
}
