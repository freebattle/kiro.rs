// 凭据状态响应
export interface CredentialsStatusResponse {
  total: number
  available: number
  currentId: number
  credentials: CredentialStatusItem[]
}

// 单个凭据状态
export interface CredentialStatusItem {
  id: number
  localIde: boolean
  priority: number
  disabled: boolean
  failureCount: number
  isCurrent: boolean
  expiresAt: string | null
  authMethod: string | null
  hasProfileArn: boolean
  email?: string
  refreshTokenHash?: string
  apiKeyHash?: string
  maskedApiKey?: string
  successCount: number
  lastUsedAt: string | null
  hasProxy: boolean
  proxyUrl?: string
  refreshFailureCount: number
  disabledReason?: DisabledReason
  endpoint: string
  provider?: string
  startUrl?: string
  authRegion?: string
  subscriptionTitle?: string
  quotaExhaustedAt?: string
  lastError?: string
  lastErrorAt?: string
}

export type DisabledReason =
  | 'Manual'
  | 'TooManyFailures'
  | 'TooManyRefreshFailures'
  | 'QuotaExceeded'
  | 'InvalidRefreshToken'
  | 'InvalidConfig'

// 余额响应
export interface BalanceResponse {
  id: number
  subscriptionTitle: string | null
  currentUsage: number
  usageLimit: number
  remaining: number
  usagePercentage: number
  nextResetAt: number | null
}

// 成功响应
export interface SuccessResponse {
  success: boolean
  message: string
}

// 错误响应
export interface AdminErrorResponse {
  error: {
    type: string
    message: string
  }
}

// 请求类型
export interface SetDisabledRequest {
  disabled: boolean
}

export interface SetPriorityRequest {
  priority: number
}

// 添加凭据请求
export interface AddCredentialRequest {
  refreshToken?: string
  authMethod?: 'social' | 'idc' | 'api_key'
  clientId?: string
  clientSecret?: string
  priority?: number
  authRegion?: string
  apiRegion?: string
  machineId?: string
  proxyUrl?: string
  proxyUsername?: string
  proxyPassword?: string
  kiroApiKey?: string
  endpoint?: string
}

// 添加凭据响应
export interface AddCredentialResponse {
  success: boolean
  message: string
  credentialId: number
  email?: string
}

// ============ OAuth 登录授权 ============

export interface StartIdcLoginRequest {
  /** 重新登录时可留空，后端沿用凭据原有的 authRegion */
  region: string
  startUrl?: string
  priority?: number
  email?: string
  proxyUrl?: string
}

export interface StartIdcLoginResponse {
  sessionId: string
  userCode: string
  verificationUri: string
  verificationUriComplete?: string
  expiresAt: string
  pollInterval: number
}

export type PollIdcLoginResponse =
  | { status: 'pending' }
  | { status: 'continue'; nextUrl: string }
  | { status: 'success'; credentialId: number }
  | { status: 'expired' }

export interface StartSocialLoginRequest {
  priority?: number
  email?: string
  proxyUrl?: string
  authEndpoint?: string
  /** 企业 SSO 直连：跳过 Kiro 网页，portalUrl 直接返回 IdP 授权链接 */
  directExternalIdp?: boolean
  /** 直连时的 IdP 配置；留空则沿用目标凭据或已有企业 SSO 凭据 */
  issuerUrl?: string
  clientId?: string
  scopes?: string
}

export interface CompleteSocialLoginRequest {
  code?: string
  state?: string
  loginOption?: string
  path?: string
  issuerUrl?: string
  clientId?: string
  scopes?: string
  loginHint?: string
}

export interface StartSocialLoginResponse {
  sessionId: string
  portalUrl: string
  expiresAt: string
}

export type PollSocialLoginResponse = PollIdcLoginResponse
