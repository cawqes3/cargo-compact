use std::collections::HashSet;use std::io::Read;
fn main(){let avg:usize=std::env::args().nth(1).unwrap().parse().unwrap();
let mut g=[0u64;256];let mut s=0x9E3779B97F4A7C15u64;for x in g.iter_mut(){s^=s<<13;s^=s>>7;s^=s<<17;*x=s;}
let mask=(avg as u64).next_power_of_two()-1;let (mn,mx)=(avg/4,avg*4);
let mut seen=HashSet::new();let(mut tot,mut uniq)=(0usize,0usize);let mut whole=0usize;
for f in std::env::args().skip(2){let mut d=Vec::new();std::fs::File::open(&f).unwrap().read_to_end(&mut d).unwrap();
whole+=zstd::encode_all(&d[..],3).unwrap().len();
let mut i=0;while i<d.len(){let mut h=0u64;let mut j=i;let end=(i+mx).min(d.len());let mut cut=end;
while j<end{h=(h<<1).wrapping_add(g[d[j] as usize]);j+=1;if j-i>=mn&&(h&mask)==0{cut=j;break;}}
let c=&d[i..cut];tot+=c.len();let k=blake(c);if seen.insert(k){uniq+=zstd::encode_all(c,3).unwrap().len();}i=cut;}}
println!("avg={} raw={} whole-file-zstd={} cdc-dedup+zstd={}",avg,tot,whole,uniq);}
fn blake(c:&[u8])->(u64,u64,usize){let mut a=0xcbf29ce484222325u64;let mut b=0x84222325cbf29ce4u64;for &x in c{a=(a^x as u64).wrapping_mul(0x100000001b3);b=(b.rotate_left(5)^x as u64).wrapping_mul(0x9E3779B97F4A7C15);}(a,b,c.len())}
