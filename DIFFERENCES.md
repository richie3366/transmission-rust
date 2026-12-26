# Differences from the C++ version

Each entry is a deliberate change in behaviour. Anything else that differs is a bug.

| Area | C++ behaviour | Rust behaviour |
|---|---|---|
| MIME types | `x_b`, `x_t`, `x32` and `x3d` files are reported as `application/octet-stream` because the lookup table is not sorted | Their real type is returned |
| Creating torrents | Two files whose paths differ only by case are treated as one, and the other is left out | Both files are included |
| Creating torrents | A file that shrinks while it is read makes the program hang | An error is reported |
| Creating torrents | `transmission-create .` names the torrent `.` | The torrent is named after the current folder |
| Editing torrents | The whole file is encoded again, which changes the info-hash if its keys were not sorted | The info dictionary keeps its original bytes |
| Reading torrents | Negative file sizes become huge positive ones | They are rejected |
| Tracker lists | Trackers in one tier are sorted by when their URL was first seen by the program | They keep the order in which they were added |
| Removing torrents | A torrent with an empty name also cleans up the rest of the download folder | Only the torrent's own folder is cleaned |
| Moving files between disks | The modification time is lost on Linux, so the torrent is checked again | It is kept |
| Reading files | Reading past the end of a file that is too short counts as success | It is an error |
| Watch folder | A file name is ignored forever after one file with that name was added | The name can be used again once the file is gone |
| Scripts | Finished child processes of the whole program are collected, including those of other libraries | Only the script's own process is collected |
| Error messages | Messages about invalid data end with an error number that depends on the system | They have no number. Messages from the system itself still have one |
| `transmission-edit` | With several actions at once, an earlier change is lost if a later action changes nothing | Every change is saved |
| `transmission-edit` | Files that cannot be saved are counted as changed, without a message | The error is shown |
| uTP | When a peer's data is read after the receive window was full, the peer is not told and may wait up to 15 seconds | The peer is told at once |
| uTP | If the answer to a connection request is lost, repeated requests are ignored and the connection fails | The answer is sent again |
| uTP | Connections with ID 65535 never work | They work |
| uTP | A peer that ignores the receive window can fill the memory | Its packets are dropped beyond twice the window |
| uTP | A refused connection is reported as reset | It is reported as refused |
| DHT | Fields are found by searching a message for text, so data such as a hash can be mistaken for a field | Messages are parsed |
| DHT | Host names of the first nodes are looked up while everything else waits | They are looked up in the background, and saved nodes are contacted meanwhile |
| DHT | Without IPv6, the public bootstrap servers are always contacted, even when IPv4 works well | Only address families that are in use count |
