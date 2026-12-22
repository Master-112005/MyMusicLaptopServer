// HomeTunes built-in Tailscale sidecar.
//
// This helper embeds a userspace Tailscale node with tsnet (no Tailscale app,
// service, admin rights, or system VPN adapter needed). It accepts connections
// on the tailnet and forwards them byte-for-byte to the loopback upstream port
// where HomeTunes' HTTP server is listening.
//
// The Rust front-end talks to this process over line-delimited JSON on
// stdin/stdout. Nothing is printed to stdout except protocol messages.
package main

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"tailscale.com/tsnet"
)

const (
	maxConnections    = 512
	copyBufferSize    = 64 * 1024
	pollInterval      = 400 * time.Millisecond
	statusQueryTimout = 4 * time.Second
)

// status is the snapshot shared with the Rust front-end and the window.
type status struct {
	Revision      int      `json:"revision"`
	State         string   `json:"state"`
	Running       bool     `json:"running"`
	Connected     bool     `json:"connected"`
	SignedIn      bool     `json:"signedIn"`
	AuthURL       string   `json:"authUrl"`
	Error         string   `json:"error"`
	IPs           []string `json:"ips"`
	ListenerReady bool     `json:"listenerReady"`
	ListenerPort  int      `json:"listenerPort"`
	ListenerError string   `json:"listenerError"`
	UpstreamPort  int      `json:"upstreamPort"`
}

func (s status) copy() status {
	out := s
	out.IPs = append([]string{}, s.IPs...)
	if out.IPs == nil {
		out.IPs = []string{}
	}
	return out
}

func (s status) signature() string {
	return fmt.Sprintf("%s\n%t\n%t\n%t\n%s\n%s\n%s\n%t\n%d\n%s\n%d",
		s.State, s.Running, s.Connected, s.SignedIn, s.AuthURL, s.Error,
		strings.Join(s.IPs, ","), s.ListenerReady, s.ListenerPort,
		s.ListenerError, s.UpstreamPort)
}

type command struct {
	ID           int    `json:"id"`
	Command      string `json:"command"`
	PublicPort   int    `json:"publicPort"`
	UpstreamPort int    `json:"upstreamPort"`
}

type wireMessage struct {
	ID     int     `json:"id,omitempty"`
	OK     bool    `json:"ok"`
	Error  string  `json:"error,omitempty"`
	Event  string  `json:"event,omitempty"`
	Status *status `json:"status,omitempty"`
}

type emitter struct {
	mu  sync.Mutex
	enc *json.Encoder
}

func newEmitter(w io.Writer) *emitter {
	return &emitter{enc: json.NewEncoder(w)}
}

func (e *emitter) send(msg wireMessage) {
	e.mu.Lock()
	defer e.mu.Unlock()
	_ = e.enc.Encode(msg)
}

func (e *emitter) eventStatus(s status) {
	snap := s.copy()
	e.send(wireMessage{Event: "status", Status: &snap})
}

func (e *emitter) response(id int, s status, err error) {
	snap := s.copy()
	msg := wireMessage{ID: id, OK: err == nil, Status: &snap}
	if err != nil {
		msg.Error = err.Error()
	}
	e.send(msg)
}

type manager struct {
	stateDir string
	hostname string
	emit     *emitter

	mu                 sync.Mutex
	current            status
	revision           int
	srv                *tsnet.Server
	nodeGen            int
	pollCancel         context.CancelFunc
	listener           net.Listener
	listenerPort       int
	listenerErr        string
	signedInPersisted  bool
	conns              map[net.Conn]struct{}
	// desired listener configuration, kept while the node is starting or
	// while the front-end has asked us to forward to its loopback server.
	desiredPublicPort   int
	desiredUpstreamPort int
}

func newManager(stateDir, hostname string, emit *emitter) *manager {
	return &manager{
		stateDir: stateDir,
		hostname: hostname,
		emit:     emit,
		current: status{
			State: "Stopped",
			IPs:   []string{},
		},
		conns: make(map[net.Conn]struct{}),
	}
}

// updateLocked mutates the status and returns the new snapshot plus whether
// the user-visible content changed. The revision grows monotonically so the
// Rust side can ignore an older response that arrives after a newer event.
func (m *manager) updateLocked(fn func(*status)) (status, bool) {
	before := m.current.copy()
	fn(&m.current)
	if m.current.IPs == nil {
		m.current.IPs = []string{}
	}
	changed := before.signature() != m.current.signature()
	if changed {
		m.revision++
		m.current.Revision = m.revision
	} else {
		m.current.Revision = m.revision
	}
	return m.current.copy(), changed
}

func (m *manager) snapshotLocked() status {
	m.current.Revision = m.revision
	return m.current.copy()
}

func (m *manager) snapshot() status {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.snapshotLocked()
}

func (m *manager) start() (status, error) {
	m.mu.Lock()
	if m.srv != nil {
		snap := m.snapshotLocked()
		m.mu.Unlock()
		return snap, nil
	}
	if err := os.MkdirAll(m.stateDir, 0o700); err != nil {
		snap, changed := m.updateLocked(func(s *status) {
			s.State = "Stopped"
			s.Running = false
			s.Connected = false
			s.AuthURL = ""
			s.Error = "Could not create the Tailscale state directory: " + err.Error()
			s.IPs = []string{}
		})
		m.mu.Unlock()
		if changed {
			m.emit.eventStatus(snap)
		}
		return snap, nil
	}

	// Remember whether this node was signed in before, like the phone app
	// persists its "signed in" flag across restarts. The marker is cleared as
	// soon as Tailscale reports NeedsLogin and removed on sign-out.
	m.signedInPersisted = m.hasSignedInMarker()

	// No auth key is compiled in, read from settings, or inherited from the
	// environment: tsnet must give us a browser login URL instead.
	_ = os.Unsetenv("TS_AUTHKEY")
	_ = os.Unsetenv("TS_AUTH_KEY")

	srv := &tsnet.Server{
		Dir:      m.stateDir,
		Hostname: m.hostname,
		AuthKey:  "",
	}
	if err := srv.Start(); err != nil {
		_ = srv.Close()
		snap, changed := m.updateLocked(func(s *status) {
			s.State = "Stopped"
			s.Running = false
			s.Connected = false
			s.AuthURL = ""
			s.Error = err.Error()
			s.IPs = []string{}
			s.ListenerReady = false
			s.ListenerPort = 0
			s.ListenerError = ""
		})
		m.mu.Unlock()
		if changed {
			m.emit.eventStatus(snap)
		}
		return snap, nil
	}

	m.nodeGen++
	gen := m.nodeGen
	if m.pollCancel != nil {
		m.pollCancel()
	}
	pollCtx, cancel := context.WithCancel(context.Background())
	m.pollCancel = cancel
	m.srv = srv
	snap, changed := m.updateLocked(func(s *status) {
		s.State = "Starting"
		s.Running = true
		s.Connected = false
		s.AuthURL = ""
		s.Error = ""
		s.IPs = []string{}
		s.SignedIn = m.signedInPersisted
	})
	m.mu.Unlock()
	if changed {
		m.emit.eventStatus(snap)
	}
	go m.pollLoop(pollCtx, srv, gen)
	return snap, nil
}

func (m *manager) stop() (status, error) {
	m.mu.Lock()
	m.nodeGen++
	if m.pollCancel != nil {
		m.pollCancel()
		m.pollCancel = nil
	}
	m.closeListenerLocked()
	m.listenerErr = ""
	m.desiredPublicPort = 0
	m.desiredUpstreamPort = 0
	srv := m.srv
	m.srv = nil
	snap, changed := m.updateLocked(func(s *status) {
		s.State = "Stopped"
		s.Running = false
		s.Connected = false
		s.AuthURL = ""
		s.Error = ""
		s.IPs = []string{}
		s.ListenerReady = false
		s.ListenerPort = 0
		s.ListenerError = ""
		s.UpstreamPort = 0
	})
	m.mu.Unlock()
	if srv != nil {
		_ = srv.Close()
	}
	if changed {
		m.emit.eventStatus(snap)
	}
	return snap, nil
}

func (m *manager) signOut() (status, error) {
	m.mu.Lock()
	m.nodeGen++
	if m.pollCancel != nil {
		m.pollCancel()
		m.pollCancel = nil
	}
	m.closeListenerLocked()
	m.listenerErr = ""
	m.desiredPublicPort = 0
	m.desiredUpstreamPort = 0
	srv := m.srv
	m.srv = nil
	snap, changed := m.updateLocked(func(s *status) {
		s.State = "Stopped"
		s.Running = false
		s.Connected = false
		s.SignedIn = false
		s.AuthURL = ""
		s.Error = ""
		s.IPs = []string{}
		s.ListenerReady = false
		s.ListenerPort = 0
		s.ListenerError = ""
		s.UpstreamPort = 0
	})
	m.mu.Unlock()
	if changed {
		m.emit.eventStatus(snap)
	}

	if srv != nil {
		// Best effort: log out before deleting the state directory. Even if
		// the control server cannot be reached right now, forgetting the
		// local node state signs this computer out.
		if lc, err := srv.LocalClient(); err == nil {
			ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
			_ = lc.Logout(ctx)
			cancel()
		}
		_ = srv.Close()
	}
	m.signedInPersisted = false

	var removeErr error
	for attempt := 0; attempt < 10; attempt++ {
		if err := os.RemoveAll(m.stateDir); err == nil {
			removeErr = nil
			break
		} else {
			removeErr = err
			time.Sleep(150 * time.Millisecond)
		}
	}
	if removeErr != nil {
		m.mu.Lock()
		snap, changed = m.updateLocked(func(s *status) {
			s.Error = "Could not clear Tailscale state: " + removeErr.Error()
		})
		m.mu.Unlock()
		if changed {
			m.emit.eventStatus(snap)
		}
		return snap, errors.New(snap.Error)
	}
	return snap, nil
}

func validPort(port int) bool {
	return port >= 1 && port <= 65535
}

const signedInMarkerName = ".hometunes-signed-in"

func (m *manager) hasSignedInMarker() bool {
	info, err := os.Stat(filepath.Join(m.stateDir, signedInMarkerName))
	return err == nil && !info.IsDir()
}

func (m *manager) writeSignedInMarker() {
	_ = os.WriteFile(filepath.Join(m.stateDir, signedInMarkerName), []byte("signed-in\n"), 0o600)
}

func (m *manager) clearSignedInMarker() {
	_ = os.Remove(filepath.Join(m.stateDir, signedInMarkerName))
}

func (m *manager) setListener(publicPort, upstreamPort int) (status, error) {
	if !validPort(publicPort) || !validPort(upstreamPort) {
		return m.snapshot(), errors.New("invalid Tailscale listener port")
	}
	m.mu.Lock()
	portChanged := m.desiredPublicPort != publicPort
	m.desiredPublicPort = publicPort
	m.desiredUpstreamPort = upstreamPort
	if m.listener != nil && m.listenerPort != publicPort {
		m.closeListenerLocked()
		m.listenerErr = ""
	} else if portChanged {
		// A failed listen on another port should not stick to a new port.
		m.listenerErr = ""
	}
	m.ensureListenerLocked()
	snap, changed := m.syncListenerStatusLocked()
	errText := ""
	if m.listenerErr != "" {
		errText = m.listenerErr
	}
	m.mu.Unlock()
	if changed {
		m.emit.eventStatus(snap)
	}
	if errText != "" {
		return snap, errors.New(errText)
	}
	return snap, nil
}

func (m *manager) clearListener() (status, error) {
	m.mu.Lock()
	m.closeListenerLocked()
	m.listenerErr = ""
	m.desiredPublicPort = 0
	m.desiredUpstreamPort = 0
	snap, changed := m.updateLocked(func(s *status) {
		s.ListenerReady = false
		s.ListenerPort = 0
		s.ListenerError = ""
		s.UpstreamPort = 0
	})
	m.mu.Unlock()
	if changed {
		m.emit.eventStatus(snap)
	}
	return snap, nil
}

// syncListenerStatusLocked copies the listener fields from manager state into
// the status snapshot, bumps the revision and reports whether anything
// user-visible changed.
func (m *manager) syncListenerStatusLocked() (status, bool) {
	snap, changed := m.updateLocked(func(s *status) {
		s.ListenerReady = m.listener != nil
		s.ListenerPort = 0
		if m.listener != nil {
			s.ListenerPort = m.listenerPort
		}
		s.ListenerError = ""
		if m.listener == nil {
			s.ListenerError = m.listenerErr
		}
		s.UpstreamPort = m.desiredUpstreamPort
	})
	return snap, changed
}

// closeListenerLocked closes the tailnet listener and all forwarded
// connections. The desired ports are handled by the caller.
func (m *manager) closeListenerLocked() {
	if m.listener != nil {
		_ = m.listener.Close()
		m.listener = nil
	}
	m.listenerPort = 0
	for conn := range m.conns {
		_ = conn.Close()
	}
	m.conns = make(map[net.Conn]struct{})
}

func (m *manager) ensureListenerLocked() {
	if m.srv == nil || !m.current.Connected {
		return
	}
	if m.listener != nil || !validPort(m.desiredPublicPort) || !validPort(m.desiredUpstreamPort) {
		return
	}
	ln, err := m.srv.Listen("tcp", fmt.Sprintf(":%d", m.desiredPublicPort))
	if err != nil {
		m.listenerErr = "Could not listen on Tailscale port: " + err.Error()
		return
	}
	m.listener = ln
	m.listenerPort = m.desiredPublicPort
	m.listenerErr = ""
	go m.acceptLoop(ln)
}

func (m *manager) pollLoop(ctx context.Context, srv *tsnet.Server, gen int) {
	m.refreshNode(srv, gen)
	ticker := time.NewTicker(pollInterval)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			m.refreshNode(srv, gen)
		}
	}
}

func (m *manager) refreshNode(srv *tsnet.Server, gen int) {
	lc, err := srv.LocalClient()
	if err != nil {
		return
	}
	qctx, cancel := context.WithTimeout(context.Background(), statusQueryTimout)
	st, err := lc.StatusWithoutPeers(qctx)
	cancel()
	if err != nil || st == nil {
		return
	}

	ips := make([]string, 0, len(st.TailscaleIPs))
	for _, ip := range st.TailscaleIPs {
		if ip.IsValid() {
			ips = append(ips, ip.String())
		}
	}
	state := st.BackendState
	if state == "" {
		state = "NoState"
	}
	connected := state == "Running"

	m.mu.Lock()
	if m.srv != srv || m.nodeGen != gen {
		m.mu.Unlock()
		return
	}
	if connected && !m.signedInPersisted {
		m.writeSignedInMarker()
		m.signedInPersisted = true
	} else if state == "NeedsLogin" && m.signedInPersisted {
		m.clearSignedInMarker()
		m.signedInPersisted = false
	}
	_, changed := m.updateLocked(func(s *status) {
		s.State = state
		s.Running = true
		s.Connected = connected
		s.IPs = ips
		if connected {
			s.SignedIn = true
			s.AuthURL = ""
			s.Error = ""
		} else {
			s.AuthURL = st.AuthURL
			if state == "NeedsLogin" {
				s.SignedIn = false
			} else if m.signedInPersisted {
				s.SignedIn = true
			}
		}
	})
	if connected {
		m.ensureListenerLocked()
	}
	listenerSnap, listenerChanged := m.syncListenerStatusLocked()
	m.mu.Unlock()
	if changed || listenerChanged {
		m.emit.eventStatus(listenerSnap)
	}
}

func (m *manager) acceptLoop(ln net.Listener) {
	for {
		client, err := ln.Accept()
		if err != nil {
			m.mu.Lock()
			if m.listener == ln {
				// The listener died unexpectedly. Clear it so the status poll
				// re-creates it on the next tick.
				_ = ln.Close()
				m.listener = nil
				m.listenerPort = 0
				m.listenerErr = "Tailscale listener stopped: " + err.Error()
				snap, changed := m.syncListenerStatusLocked()
				m.mu.Unlock()
				if changed {
					m.emit.eventStatus(snap)
				}
			} else {
				m.mu.Unlock()
			}
			return
		}
		m.mu.Lock()
		if m.listener != ln || len(m.conns) >= maxConnections || !validPort(m.desiredUpstreamPort) {
			m.mu.Unlock()
			_ = client.Close()
			continue
		}
		upstreamPort := m.desiredUpstreamPort
		m.conns[client] = struct{}{}
		m.mu.Unlock()
		go m.forward(ln, client, upstreamPort)
	}
}

func (m *manager) forward(ln net.Listener, client net.Conn, upstreamPort int) {
	defer func() {
		_ = client.Close()
		m.mu.Lock()
		delete(m.conns, client)
		m.mu.Unlock()
	}()

	upstream, err := net.DialTimeout("tcp", fmt.Sprintf("127.0.0.1:%d", upstreamPort), 10*time.Second)
	if err != nil {
		return
	}
	m.mu.Lock()
	if m.listener != ln {
		m.mu.Unlock()
		_ = upstream.Close()
		return
	}
	m.conns[upstream] = struct{}{}
	m.mu.Unlock()
	defer func() {
		_ = upstream.Close()
		m.mu.Lock()
		delete(m.conns, upstream)
		m.mu.Unlock()
	}()

	if tc, ok := client.(*net.TCPConn); ok {
		_ = tc.SetNoDelay(true)
		_ = tc.SetKeepAlive(true)
	}
	if tc, ok := upstream.(*net.TCPConn); ok {
		_ = tc.SetNoDelay(true)
		_ = tc.SetKeepAlive(true)
	}

	proxyConnections(client, upstream)
}

// proxyConnections copies bytes in both directions, half-closing each write
// side at EOF so HTTP keep-alive, Range requests and long streams work without
// buffering a whole song.
func proxyConnections(client, upstream net.Conn) {
	var wg sync.WaitGroup
	wg.Add(2)
	copyDir := func(dst, src net.Conn, srcIsUpstream bool) {
		defer wg.Done()
		buf := make([]byte, copyBufferSize)
		_, err := io.CopyBuffer(dst, src, buf)
		if err != nil {
			_ = dst.Close()
			_ = src.Close()
			return
		}
		if cw, ok := dst.(interface{ CloseWrite() error }); ok {
			_ = cw.CloseWrite()
			return
		}
		if srcIsUpstream {
			// Without half-close support, end the client side after the
			// upstream response is complete so the client does not hang.
			_ = dst.Close()
		}
	}
	go copyDir(upstream, client, false)
	go copyDir(client, upstream, true)
	wg.Wait()
}

func (m *manager) shutdown() (status, error) {
	return m.stop()
}

func main() {
	stateDir := flag.String("state-dir", "", "directory that stores the Tailscale node state")
	hostname := flag.String("hostname", "", "Tailscale node hostname")
	flag.Parse()

	if *stateDir == "" {
		fmt.Fprintln(os.Stderr, "hometunes-tailscale: --state-dir is required")
		os.Exit(2)
	}
	if *hostname == "" {
		*hostname = "mymusic-windows"
	}
	absState, err := filepath.Abs(*stateDir)
	if err == nil {
		*stateDir = absState
	}
	// tsnet looks at TS_AUTHKEY when AuthKey is empty. The built-in mode is
	// browser-login only, so make sure no inherited environment variable can
	// silently turn it into a key-based node.
	_ = os.Unsetenv("TS_AUTHKEY")
	_ = os.Unsetenv("TS_AUTH_KEY")

	out := newEmitter(os.Stdout)
	m := newManager(*stateDir, *hostname, out)
	initial := m.snapshot()
	out.send(wireMessage{Event: "status", Status: &initial})

	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 64*1024), 1024*1024)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var cmd command
		if err := json.Unmarshal([]byte(line), &cmd); err != nil {
			out.send(wireMessage{OK: false, Error: "invalid command: " + err.Error()})
			continue
		}
		switch cmd.Command {
		case "start":
			snap, err := m.start()
			out.response(cmd.ID, snap, err)
		case "stop":
			snap, err := m.stop()
			out.response(cmd.ID, snap, err)
		case "signOut":
			snap, err := m.signOut()
			out.response(cmd.ID, snap, err)
		case "setListener":
			snap, err := m.setListener(cmd.PublicPort, cmd.UpstreamPort)
			out.response(cmd.ID, snap, err)
		case "clearListener":
			snap, err := m.clearListener()
			out.response(cmd.ID, snap, err)
		case "status":
			snap := m.snapshot()
			out.response(cmd.ID, snap, nil)
		case "shutdown":
			snap, err := m.shutdown()
			out.response(cmd.ID, snap, err)
			return
		default:
			out.response(cmd.ID, m.snapshot(), fmt.Errorf("unknown command %q", cmd.Command))
		}
	}
	// Parent closed stdin (for example while exiting): close the node cleanly.
	_, _ = m.stop()
}
