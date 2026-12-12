use super::{Interface, IpAddr};
use windows_sys::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR},
    NetworkManagement::{IpHelper::*, Ndis::IfOperStatusUp},
    Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6},
};

pub fn interfaces() -> Option<Vec<Interface>> {
    let mut bytes = 15 * 1024u32;
    let mut storage;
    loop {
        // Allocate with the alignment of the native list, not that of u8.
        storage = vec![
            IP_ADAPTER_ADDRESSES_LH::default();
            (bytes as usize).div_ceil(size_of::<IP_ADAPTER_ADDRESSES_LH>())
        ];
        // SAFETY: storage covers at least bytes and stays alive through traversal.
        match unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC.into(),
                0,
                std::ptr::null(),
                storage.as_mut_ptr(),
                &mut bytes,
            )
        } {
            ERROR_BUFFER_OVERFLOW => continue,
            NO_ERROR => break,
            _ => return None,
        }
    }
    let mut result = vec![];
    let mut cursor = storage.as_ptr();
    // SAFETY: the successful call above returned linked lists and terminated
    // names in storage. The address family selects each sockaddr layout.
    unsafe {
        while let Some(adapter) = cursor.as_ref() {
            cursor = adapter.Next;
            let mut n = 0;
            let name = adapter.FriendlyName;
            while !name.is_null() && *name.add(n) != 0 {
                n += 1;
            }
            let name = if n == 0 {
                String::new()
            } else {
                String::from_utf16_lossy(std::slice::from_raw_parts(name, n)).to_lowercase()
            };
            let mut addr = adapter.FirstUnicastAddress;
            while let Some(unicast) = addr.as_ref() {
                addr = unicast.Next;
                let socket = unicast.Address.lpSockaddr;
                if socket.is_null() {
                    continue;
                }
                let address = match (*socket).sa_family {
                    AF_INET => IpAddr::from(
                        (*socket.cast::<SOCKADDR_IN>())
                            .sin_addr
                            .S_un
                            .S_addr
                            .to_ne_bytes(),
                    ),
                    AF_INET6 => IpAddr::from((*socket.cast::<SOCKADDR_IN6>()).sin6_addr.u.Byte),
                    _ => continue,
                };
                result.push(Interface {
                    name: name.clone(),
                    address,
                    up: adapter.OperStatus == IfOperStatusUp,
                    loopback: adapter.IfType == IF_TYPE_SOFTWARE_LOOPBACK,
                    wireless: adapter.IfType == IF_TYPE_IEEE80211,
                });
            }
        }
    }
    Some(result)
}
