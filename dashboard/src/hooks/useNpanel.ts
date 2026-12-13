import { keepPreviousData, useMutation, useQuery, useQueryClient } from '@tanstack/react-query';

import { useApi } from '@/hooks/useApi';
import { useCurrentUser } from '@/hooks/useCurrentUser';
import { useServer } from '@/hooks/useServer';
import { fetchInstance, fetchSites } from '@/lib/api';
import type { HostPatch, HostsPage, Role, Settings, TunnelPatch } from '@/lib/api-types';

/** Poll while a deploy could be in progress, so progress bars actually move. */
const LIVE_INTERVAL = 5000;

function useKey(...parts: (string | number)[]) {
  const { user } = useCurrentUser();
  const { origin } = useServer();
  return ['npanel', origin, user?.pubkey ?? 'anonymous', ...parts];
}

export function useMe() {
  const api = useApi();

  return useQuery({
    queryKey: useKey('me'),
    queryFn: () => api!.me(),
    enabled: !!api,
    retry: false,
  });
}

/**
 * Whether this is a public account, which holds sites and nothing more: no
 * analytics, error tracking, link previews, NIP-05 names or variables. Pages
 * leave those out rather than ask the server for what it will refuse.
 */
export function useIsPublic(): boolean {
  return useMe().data?.role === 'public';
}

/**
 * Who runs this server. Unauthenticated, and so deliberately outside the
 * pubkey-namespaced key space — the homepage asks for it before anyone signs
 * in, and the answer is the same for everyone.
 */
export function useInstance() {
  const { origin } = useServer();

  return useQuery({
    queryKey: ['npanel', origin, 'instance'],
    queryFn: () => fetchInstance(origin),
    staleTime: Infinity,
  });
}

export function useStatus() {
  const api = useApi();

  return useQuery({
    queryKey: useKey('status'),
    queryFn: () => api!.status(),
    enabled: !!api,
    // Joining the Tor network takes a while after an admin turns it on, so
    // keep asking while it is expected but not there yet.
    // Nothing else here changes without the dashboard causing it.
    refetchInterval: (query) => {
      const tor = query.state.data?.tor;
      return tor?.enabled && !tor.connected ? 3000 : false;
    },
  });
}

/** What pruning would free, and how it last went. Admins only. */
export function useStorage(enabled = true) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('storage'),
    queryFn: () => api!.storage(),
    enabled: !!api && enabled,
  });
}

/** The DNS records staff must create for a hostname to reach this server. */
export function useDnsTarget() {
  const api = useApi();

  return useQuery({
    queryKey: useKey('dns'),
    queryFn: () => api!.dns(),
    enabled: !!api,
    // The server caches its own detection for the same span; asking more often
    // than that only re-reads what it already decided.
    staleTime: 5 * 60 * 1000,
  });
}

/** The site a web page names in its `Nsite-Location`, asked of the server. */
export function useResolvedAddress(address: string | undefined) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('address', address ?? ''),
    queryFn: async () => (await api!.resolveAddress(address!)).address,
    enabled: !!api && !!address,
    // What a page names is the answer for as long as the dialog is open; a
    // failed lookup is the page's to fix, not a blip worth retrying.
    staleTime: 60 * 1000,
    retry: false,
  });
}

/** A page of the sites this user manages, kept fresh while deploys could be running. */
export function useHosts(page: HostsPage) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('hosts', page.q, page.limit, page.offset),
    queryFn: () => api!.hosts(page),
    enabled: !!api,
    refetchInterval: LIVE_INTERVAL,
    // Searching or turning a page keeps the last answer on screen until the
    // next one arrives, rather than flashing back to skeletons.
    placeholderData: keepPreviousData,
  });
}

/**
 * Every site's icon by hostname, for pages that name sites in passing. Read
 * once in a while rather than polled: on a gateway with thousands of sites the
 * whole list is a big answer, and an icon seldom changes.
 */
export function useHostIcons() {
  const api = useApi();

  return useQuery({
    queryKey: useKey('host-icons'),
    queryFn: async () => new Map((await api!.hosts()).hosts.map((host) => [host.hostname, host.preview.icon])),
    enabled: !!api,
    staleTime: 5 * 60 * 1000,
  });
}

/**
 * The sites this gateway will admit to serving. Unauthenticated, like
 * {@link useInstance}, because the homepage asks before anyone signs in.
 */
export function usePublicSites() {
  const { origin } = useServer();

  return useQuery({
    queryKey: ['npanel', origin, 'sites'],
    queryFn: async () => (await fetchSites(origin)).sites,
  });
}

export function useHost(hostname: string | undefined) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('host', hostname ?? ''),
    queryFn: async () => (await api!.host(hostname!)).host,
    enabled: !!api && !!hostname,
    refetchInterval: LIVE_INTERVAL,
  });
}

export function useVersions(hostname: string | undefined) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('versions', hostname ?? ''),
    queryFn: () => api!.versions(hostname!),
    enabled: !!api && !!hostname,
    refetchInterval: LIVE_INTERVAL,
  });
}

export function useDeployLog(hostname: string | undefined, eventId: string | undefined) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('deploy-log', hostname ?? '', eventId ?? ''),
    queryFn: () => api!.deployLog(hostname!, eventId!),
    enabled: !!api && !!hostname && !!eventId,
  });
}

export function useFiles(hostname: string | undefined, eventId?: string) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('files', hostname ?? '', eventId ?? 'active'),
    queryFn: () => api!.files(hostname!, eventId),
    enabled: !!api && !!hostname,
  });
}

export function useGrants(hostname: string | undefined, enabled = true) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('grants', hostname ?? ''),
    queryFn: async () => (await api!.grants(hostname!)).grants,
    enabled: !!api && !!hostname && enabled,
  });
}

/** The NIP-05 names this site serves, which shadow any `nostr.json` it deploys. */
export function useNip05Names(hostname: string | undefined, enabled = true) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('nip05', hostname ?? ''),
    queryFn: async () => (await api!.nip05Names(hostname!)).names,
    enabled: !!api && !!hostname && enabled,
  });
}

/** The variables this site's pages read as `window.ENV`. */
export function useEnvVariables(hostname: string | undefined) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('env', hostname ?? ''),
    queryFn: async () => (await api!.envVariables(hostname!)).variables,
    enabled: !!api && !!hostname,
  });
}

export function useUsers(enabled = true) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('users'),
    queryFn: async () => (await api!.users()).users,
    enabled: !!api && enabled,
  });
}

export function useSettings(enabled = true) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('settings'),
    queryFn: () => api!.settings(),
    enabled: !!api && enabled,
  });
}

/** What the link preview cache holds. Admins only. */
export function useLinkPreviews(enabled = true) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('link-previews'),
    queryFn: () => api!.linkPreviews(),
    enabled: !!api && enabled,
    // The counts move as crawlers come and go, which nothing here causes.
    refetchInterval: 10_000,
  });
}

export function useAuditLog(enabled = true) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('audit-log'),
    queryFn: async () => (await api!.auditLog()).entries,
    enabled: !!api && enabled,
  });
}

/** Every tunnel and every agent waiting to be one. Admins only. */
export function useTunnels(enabled = true) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('tunnels'),
    queryFn: () => api!.tunnels(),
    enabled: !!api && enabled,
    // Agents connect, drop, and ask to be let in without the dashboard
    // causing any of it.
    refetchInterval: LIVE_INTERVAL,
  });
}

/** One tunnel, kept current: its agent connects and drops on its own. Admins only. */
export function useTunnel(hostname: string | undefined) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('tunnel', hostname ?? ''),
    queryFn: async () => (await api!.tunnel(hostname!)).tunnel,
    enabled: !!api && !!hostname,
    refetchInterval: LIVE_INTERVAL,
    retry: false,
  });
}

/** The agent showing `code`, waiting to be authorized. */
export function useTunnelRequest(code: string | undefined, enabled = true) {
  const api = useApi();

  return useQuery({
    queryKey: useKey('tunnel-request', code ?? ''),
    queryFn: () => api!.tunnelRequest(code!),
    enabled: !!api && !!code && enabled,
    retry: false,
  });
}

/** Invalidate every npanel query after a change. */
function useInvalidate() {
  const queryClient = useQueryClient();
  return () => queryClient.invalidateQueries({ queryKey: ['npanel'] });
}

export function useCreateHost() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: (input: { hostname: string; address: string; hidden?: boolean; redirect_www?: boolean }) =>
      api!.createHost(input),
    onSuccess: invalidate,
  });
}

export function useUpdateHost() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    // `hostname` names the host being changed, and the patch may rename it, so
    // the two can't share a field.
    mutationFn: (input: { hostname: string; patch: HostPatch }) =>
      api!.updateHost(input.hostname, input.patch),
    onSuccess: invalidate,
  });
}

export function useDeleteHost() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: (hostname: string) => api!.deleteHost(hostname),
    onSuccess: invalidate,
  });
}

export function useSyncHost() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: (hostname: string) => api!.syncHost(hostname),
    onSuccess: invalidate,
  });
}

export function useSetGrants() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: (input: { hostname: string; pubkeys: string[] }) => api!.setGrants(input.hostname, input.pubkeys),
    onSuccess: invalidate,
  });
}

export function useSetNip05Name() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: (input: { hostname: string; name: string; pubkey: string; relays: string[] }) =>
      api!.setNip05Name(input.hostname, input.name, { pubkey: input.pubkey, relays: input.relays }),
    onSuccess: invalidate,
  });
}

export function useDeleteNip05Name() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: (input: { hostname: string; name: string }) =>
      api!.deleteNip05Name(input.hostname, input.name),
    onSuccess: invalidate,
  });
}

export function useSetEnvVariable() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: (input: { hostname: string; name: string; value: string }) =>
      api!.setEnvVariable(input.hostname, input.name, input.value),
    onSuccess: invalidate,
  });
}

export function useDeleteEnvVariable() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: (input: { hostname: string; name: string }) => api!.deleteEnvVariable(input.hostname, input.name),
    onSuccess: invalidate,
  });
}

export function useCreateUser() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: (input: { pubkey: string; role: Role }) => api!.createUser(input),
    onSuccess: invalidate,
  });
}

export function useUpdateUser() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: (input: { pubkey: string; role: Role }) =>
      api!.updateUser(input.pubkey, input.role),
    onSuccess: invalidate,
  });
}

export function useDeleteUser() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: (pubkey: string) => api!.deleteUser(pubkey),
    onSuccess: invalidate,
  });
}

export function useUpdateSettings() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: (patch: Partial<Settings>) => api!.updateSettings(patch),
    onSuccess: invalidate,
  });
}

export function useRefreshLinkPreview() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: (url: string) => api!.refreshLinkPreview(url),
    onSuccess: invalidate,
  });
}

export function useClearLinkPreviews() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: () => api!.clearLinkPreviews(),
    onSuccess: invalidate,
  });
}

export function useApproveTunnel() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: (input: { code: string; hostname: string }) => api!.approveTunnel(input.code, input.hostname),
    onSuccess: invalidate,
  });
}

export function useDenyTunnel() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: (code: string) => api!.denyTunnel(code),
    onSuccess: invalidate,
  });
}

export function useUpdateTunnel() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    // As with hosts, `hostname` names the tunnel and the patch may rename it.
    mutationFn: (input: { hostname: string; patch: TunnelPatch }) => api!.updateTunnel(input.hostname, input.patch),
    onSuccess: invalidate,
  });
}

export function useDeleteTunnel() {
  const api = useApi();
  const invalidate = useInvalidate();

  return useMutation({
    mutationFn: (hostname: string) => api!.deleteTunnel(hostname),
    onSuccess: invalidate,
  });
}
