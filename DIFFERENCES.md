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
| Blocklists | `1.2.3.4/32` blocks an address that depends on the processor | It blocks `1.2.3.4` |
| Blocklists | `.bin` files contain leftovers from memory in their unused bytes | Unused bytes are zero |
| Port forwarding | When a router refuses to forward a port, it is asked again three times a second | It is asked again after a minute |
| Local peer discovery | A torrent is announced again only after 240 seconds, even if nothing could be sent | It is announced again as soon as sending works |
| HTTP | `TR_CURL_PROXY_SSL_NO_VERIFY` turns off certificate checks for proxies | It has no effect. `TR_CURL_SSL_NO_VERIFY` covers proxies too |
| HTTP | Scrapes and announces use small socket buffers | They use the system's default |
| HTTP | Certificates are checked by curl with the certificates it was built for | They are checked with those of the system, or `CURL_CA_BUNDLE` |
| Trackers | After the tracker list of a torrent is edited, trackers that stay are not contacted again until the torrent is restarted | They go on as before |
| Trackers | If the host of a UDP tracker cannot be found, it is not tried again for an hour | It is tried again after a minute, and the error shows at once |
| Trackers | If a UDP tracker does not answer over IPv6, its answers over IPv4 are lost too | Both are independent |
| Trackers | A torrent that its tracker no longer knows shows as queued for an announcement forever | It shows as inactive |
| `transmission-show` | `--scrape` always prints `error parsing scrape response` | It prints the number of peers |
| Peers | Keepalive messages are never sent, so quiet connections are closed by the peer | They are sent after 100 seconds of silence |
| Peers | A message may claim any length, and memory is used for it | Messages over 1 MiB end the connection, except for bitfields of huge torrents |
| Peers | A cancelled request for a block that belongs to two pieces names a wrong length, so the peer ignores it | Both parts are cancelled |
| Magnet links | Pieces that peers announce before the torrent's description arrives are forgotten | They are remembered |
| Web seeds | `?`, `#` and `%` in file names are not escaped, so such files cannot be fetched | They are escaped |
| Web seeds | Blocks that a banned web seed was fetching are never requested from others | They are requested again |
| Web seeds | An empty answer is requested again without end | It counts as a failure |
| Peers | A banned peer can come back by connecting to us | It is disconnected as soon as it tells its port |
| Peers | After a piece failed its check, everybody who ever sent a part of it is blamed again if it fails once more | Only those who took part in the latest attempt are blamed |
| Peers | If plain connections are preferred and uTP fails, TCP is not tried | TCP is tried |
| Magnet links | If the first peer lies about the size of the torrent's description, the download never starts | The size that most peers name is used, and another one after a failure |
| Settings | On macOS, `idle_seeding_limit` is written in octal: 30 minutes become `"036"` | It is written as a number. Both forms are read |
| Settings | Only some combinations of weekdays for the alternative speed limits survive a restart, such as all days or the weekend | All of them do |
| Bandwidth groups | A group with the name of a setting, such as `peer-port`, comes back with another name | It keeps its name |
| Verifying | Cancelling can take until the end of a rest, which is 100 ms by default | It ends at once |
| Verifying | The times of the files are not saved, so every piece is checked once more after a restart before it is uploaded | They are saved |
| Downloading | A completed file is remembered with the time on the clock. If that is a second off, its pieces are checked again after a restart | The time of the file itself is used |
| Web seeds | If the speed limit is lower than the size of one received part, the download never goes on | It goes on, and waits longer afterwards |
| Settings | After uTP is turned on or off, the DHT keeps using sockets that are closed | It gets the new ones |
| RPC | An empty list of requests never gets an answer | It gets the error `Invalid Request` |
| RPC | `manual_announce_time` is always -1 | It is the time from which a manual announcement is possible, and -1 only if there is none |
| RPC | Changing the limits or priority of a torrent does not make it "recently active", so other clients do not notice | It does |
| RPC | `torrent_set` stops at the first problem, although some values are still changed | All values without a problem are changed, and the first problem is reported |
| RPC | Error pages contain the requested address as it was sent, including HTML | It is escaped |
| `transmission-daemon` | It accepts clients before its torrents are loaded, so they can see an empty list for a moment | It loads the torrents first |
| `transmission-daemon` | On Windows, nothing is shown if it can neither run as a service nor in a console | The error is shown |
| `transmission-daemon` | Log lines name the C++ source file, and critical errors are marked `CRT` | They name the Rust source file. Critical errors are marked `ERR` like others |
| `transmission-remote` | `--add` with several files only adds the first one | All of them are added, with the same options |
| `transmission-remote` | An address that ends with a slash, as in its own help page, becomes `//rpc` | The slash is ignored |
| `transmission-remote` | It aborts if the ratio of a filter is not a number | An error is reported |
| `transmission-remote` | Options with an invalid value still send a request, which changes nothing, and errors about numbers are not separated | No request is sent, and each error has its own line |
| `transmission-remote` | With `--ssl`, no certificate is ever checked | The same, but the new option `--ssl-verify` checks it |
| `transmission-remote` | If a torrent cannot be added, the options after it change the torrents that were chosen before | They change nothing |
| `transmission-remote` | Passwords are only sent after the server has asked, in any way that `curl` knows | They are sent at once, and only as `Basic` |
| `transmission-remote` | `--debug` prints what `curl` does | It prints requests and answers |
| `transmission-remote` | Empty files are 0% or `nan`% complete | They are 100% complete |
| RPC | A torrent stops up to a second after `torrent_stop`. If it is verified before that, it starts again | It stops at once and stays stopped |
| `transmission-cli` | A limit or port that is not a number becomes 0, so nothing is downloaded | An error is reported |
| `transmission-cli` | The error of a torrent is printed five times a second | It is printed when it changes |
| `transmission-cli` | If an option lacks its value, it ends without a word | An error is reported |
| `transmission-cli` | SIGTERM ends it at once, so nothing is saved | It is handled like SIGINT |
| `transmission-daemon` | It can have 1024 open files and connections on most Linux systems. Beyond that, downloads stop because their files cannot be opened | It raises this limit to 65,536, or to what the system permits |
| Slow disks | One thread uses the disk and answers clients, so clients time out while the disk is busy | Threads of their own read, write, check, move and delete the files of torrents. The program answers meanwhile |
| Slow disks | Moving a torrent, or removing it with its files, is done when the request is answered | It goes on in the background. The torrent shows problems with moving |
| Slow disks | Peers send as fast as the disk can store | The same, but up to 64 MiB may wait for the disk |
| Saved states | If the saved list of file names is damaged, files get the names of others. A check then finds that good files are bad, and the download overwrites them | The list is repaired. If files on disk were already saved under wrong names, the torrent is neither started nor checked |
| Sequential download | Pieces are requested in order even if no connected peer has all of them | They are requested in order only while a connected peer or a working web seed has all of them. Otherwise rare pieces go first |
| Sequential download | Pieces that fewer peers have still go before the others | Only the priorities of files change the order |
| Uploading | Reading from a file that is too short counts as success, so peers can get wrong data | The torrent shows that the file cannot be read |
