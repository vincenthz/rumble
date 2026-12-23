/// Network transport for the audio stream.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Transport {
    /// Reliable, ordered stream. Best on a LAN; retransmits add latency on loss.
    Tcp,
    /// Connectionless datagrams. Lower latency; tolerates loss (lost frames
    /// become short silences).
    Udp,
}
