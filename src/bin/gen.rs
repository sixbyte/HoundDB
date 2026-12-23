//! Synthetic log generator: signin.log (JSON), proxy.log (URL heavy), truth.tsv (labels)
use std::fmt::Write as _; use std::io::Write;
struct R(u64);
impl R { fn n(&mut self)->u64{ self.0=self.0.wrapping_add(0x9E3779B97F4A7C15); let mut z=self.0; z=(z^(z>>30)).wrapping_mul(0xBF58476D1CE4E5B9); z=(z^(z>>27)).wrapping_mul(0x94D049BB133111EB); z^(z>>31)}
 fn b(&mut self,m:u64)->u64{ self.n()%m } fn f(&mut self)->f64{ (self.n()>>11) as f64/(1u64<<53) as f64 }
 fn zipf(&mut self,m:u64)->u64{ ((m as f64).powf(self.f())-1.0) as u64 % m } 
 fn exp(&mut self,mean:f64)->f64{ -mean*(1.0-self.f()).ln() } }
fn uuid(r:&mut R)->String{ let a=r.n(); let b=r.n(); format!("{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",a>>32,(a>>16)&0xffff,a&0xfff,0x8000|((b>>48)&0x3fff),b&0xffffffffffff)}
fn ts(ms:i64)->String{ let s=ms/1000; let d=s/86400; let z=d+719468; let era=z/146097; let doe=z-era*146097; let yoe=(doe-doe/1460+doe/36524-doe/146096)/365; let doy=doe-(365*yoe+yoe/4-yoe/100); let mp=(5*doy+2)/153; let dd=doy-(153*mp+2)/5+1; let m=if mp<10{mp+3}else{mp-9}; let y=yoe+era*400+(m<=2) as i64; format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",y,m,dd,s/3600%24,s/60%60,s%60,ms%1000)}
#[derive(Clone)] struct Ev{t:i64,s:u32,net:u8,ev:u8,ok:bool} // net: 0 office 1 home 2 mobile 3 vpn 4 attacker
struct Sess{id:String,u:u32,atk:u32}
const DAY:i64=86_400_000;
fn main(){
 let a:Vec<String>=std::env::args().collect(); let out=&a[1]; let nsess:u32=a[2].parse().unwrap(); let nproxy:usize=a[3].parse().unwrap();
 let mut r=R(20261223); let t0:i64=1_764_547_200_000; const NU:u64=5000;
 let uas:Vec<String>=(0..60).map(|i|{let v=120+i%14; match i%4{0=>format!("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{v}.0.0.0 Safari/537.36"),1=>format!("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/{}.{} Safari/605.1.15",16+i%3,i%7),2=>format!("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{v}.0.0.0 Safari/537.36 Edg/{v}.0.{}.{}",2000+i*13,40+i),_=>format!("Mozilla/5.0 (iPhone; CPU iPhone OS 18_{} like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148",i%7)}}).collect();
 let dev:Vec<String>=(0..NU).map(|_|uuid(&mut r)).collect(); let uua:Vec<usize>=(0..NU).map(|_|r.zipf(60) as usize).collect();
 let home:Vec<(String,u32)>=(0..NU).map(|_|{let k=r.b(6);(format!("{}.{}.{}.{}",[126,118,133,60,219,221][k as usize],r.b(256),r.b(256),1+r.b(254)),[17676,2516,4713,9605,2527,18126][k as usize])}).collect();
 let evn=["SignIn","MailRead","FileAccess","MailSend","New-InboxRule","TeamsMessage"]; let apps=["Office365","Exchange Online","SharePoint Online","Exchange Online","Exchange Online","Microsoft Teams"];
 let mut ss:Vec<Sess>=vec![]; let mut ev:Vec<Ev>=vec![]; let mut truth=String::new();
 // k: 0 normal, 1..=40 full attack, 41..=50 sign-in log missing, 51..=60 rule log missing, 61..=65 slow, 66..=125 benign VPN+rule, 126..=133 benign VPN+rule+bulk mail
 for i in 0..nsess{
  let k= if i%(nsess/134)==0 {i/(nsess/134)} else {0}; let u=r.b(NU) as u32; let id=uuid(&mut r);
  let day=r.b(26) as i64; let start=t0+day*DAY+(r.f()*14.0*3_600_000.0) as i64; let mut t=start;
  let n0=if r.f()<0.6{0u8}else{1};
  if !(41..=50).contains(&k) { if r.f()<0.06 {ev.push(Ev{t:t-8000,s:i,net:n0,ev:0,ok:false});} ev.push(Ev{t,s:i,net:n0,ev:0,ok:true}); }
  let ne=5+r.exp(38.0) as u32; let sw= r.f()<0.15; let bulk=r.f()<0.004; let mut net=n0; let rule=r.f()<0.006;
  for j in 0..ne{ t+=r.exp(420_000.0) as i64+200; if sw&&k==0&&j==ne/2{net=if r.f()<0.5{2}else{3};} let e=match r.b(100){0..=44=>1,45..=69=>2,70..=77=>3,_=>5}; ev.push(Ev{t,s:i,net,ev:e,ok:r.b(200)>0}); if rule&&!sw&&k==0&&j==ne/2{ev.push(Ev{t:t+5000,s:i,net,ev:4,ok:true});} }
  if bulk&&!sw&&k==0 { for j in 0..60{ev.push(Ev{t:t+j*900,s:i,net,ev:3,ok:true});} }
  if k>0{ let n2=if k<=65{4u8}else{3}; let mut q=start+600_000+(r.f()*3.0e6) as i64; ev.push(Ev{t:q,s:i,net:n2,ev:1,ok:true}); q+=120_000+r.b(900_000) as i64;
   if !(51..=60).contains(&k){ev.push(Ev{t:q,s:i,net:n2,ev:4,ok:true});} q+=60_000;
   if (61..=65).contains(&k){q+=3*DAY;}
   if k<=65||k>=126{ for _ in 0..(25+r.b(100)){q+=300+r.b(4000) as i64; ev.push(Ev{t:q,s:i,net:n2,ev:3,ok:true});} }
   let _=writeln!(truth,"{}\t{}\t{}",id,k,match k{1..=40=>"attack_full",41..=50=>"attack_no_signin_log",51..=60=>"attack_no_rule_log",61..=65=>"attack_slow",66..=125=>"benign_vpn_rule",_=>"benign_vpn_rule_bulk"}); }
  ss.push(Sess{id,u,atk:k}); }
 ev.sort_by_key(|e|e.t);
 let mut w=std::io::BufWriter::with_capacity(1<<20,std::fs::File::create(format!("{out}/signin.log")).unwrap()); let n=ev.len(); let mut lat=0u64;
 for (i,e) in ev.iter().enumerate(){ let s=&ss[e.s as usize]; let u=s.u as usize; 
  let (ip,asn,cc)=match e.net{0=>(format!("203.0.113.{}",10+u%8),64500,"JP"),1=>(home[u].0.clone(),home[u].1,"JP"),2=>(format!("49.98.{}.{}",r.b(256),r.b(256)),9605,"JP"),3=>(format!("185.93.{}.{}",u%4,u%250),212238,if u%3==0{"US"}else{"JP"}),_=>(format!("45.{}.{}.{}",130+s.atk%20,s.atk*3%256,7+s.atk),200000+s.atk%9,["NL","US","RO","DE"][(s.atk%4) as usize])};
  let ip=if i%(n/5)==1234 {"198.51.100.77".to_string()} else {ip}; let corr=if i==n/3{"deadbeef-0000-4000-8000-00000000beef".into()}else{uuid(&mut r)}; lat=lat.wrapping_add(1);
  let ua=if e.net==4{"Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36"}else{&uas[uua[u]]};
  writeln!(w,"{{\"time\":\"{}\",\"event\":\"{}\",\"user\":\"u{:05}@corp.example.co.jp\",\"session\":\"{}\",\"ip\":\"{}\",\"asn\":{},\"country\":\"{}\",\"app\":\"{}\",\"result\":\"{}\",\"mfa\":{},\"deviceId\":\"{}\",\"ua\":\"{}\",\"latencyMs\":{},\"correlationId\":\"{}\"}}",ts(e.t),evn[e.ev as usize],u,s.id,ip,asn,cc,apps[e.ev as usize],if e.ok{"success"}else{"failure"},e.ev==0&&e.ok,dev[u],ua,20+r.exp(90.0) as u64,corr).unwrap(); }
 w.flush().unwrap(); std::fs::write(format!("{out}/truth.tsv"),truth).unwrap();
 // proxy
 let words=["api","v1","v2","assets","static","images","js","css","content","user","search","item","article","news","media","video","login","feed","ads","track","collect","graphql","docs","files"];
 let hosts:Vec<String>=(0..8000).map(|i|format!("{}{}.{}.{}",["www","cdn","api","img","static","app"][i%6],r.b(30),["contoso","fabrikam","northwind","tailspin","adatum","litware","proseware","wingtip"][r.b(8) as usize].to_string()+&r.b(900).to_string(),["example.com","example.net","example.org","example.jp"][r.b(4) as usize])).collect();
 let hashes:Vec<String>=(0..200_000).map(|_|format!("{:016x}{:016x}{:016x}{:016x}",r.n(),r.n(),r.n(),r.n())).collect();
 let b62=b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
 let mut w=std::io::BufWriter::with_capacity(1<<20,std::fs::File::create(format!("{out}/proxy.log")).unwrap()); let step=(28*DAY) as f64/nproxy as f64; let mut t=t0 as f64;
 for i in 0..nproxy{ t+=r.exp(step); let u=r.zipf(NU) as usize; let hx=r.zipf(8000); let h:&str=if i%(nproxy/7)==777{"cdn-update-check.badsite.test"}else{&hosts[hx as usize]};
  let mut url=format!("https://{h}"); for _ in 0..1+r.b(4){url.push('/');url.push_str(words[r.zipf(24) as usize]);} if r.b(3)==0{let _=write!(url,"/{}",r.b(5_000_000));}
  let q=r.b(4); if q>=1{let _=write!(url,"?id={}",r.b(100_000));} if q>=2{url.push_str("&sid=");for _ in 0..22{url.push(b62[r.b(62) as usize] as char);}} if q==3{let _=write!(url,"&ts={}",t as i64);}
  let m=if r.b(10)<8{"GET"}else{"POST"}; let st=[200,200,200,200,200,200,304,204,404,302,403,500][r.b(12) as usize]; let hs:&str=if i%(nproxy/3)==4242{"bad0bad0bad0bad0bad0bad0bad0bad0bad0bad0bad0bad0bad0bad0bad0bad0"} else if r.b(4)==0{&hashes[r.zipf(200_000) as usize]}else{"-"};
  writeln!(w,"{} 10.{}.{}.{} u{:05} {} {} {} {} {} \"{}\" {} {}",ts(t as i64),u/256/16,u/256,u%256,u,m,url,st,if st==200{r.exp(24000.0) as u64+120}else{0},3+r.exp(80.0) as u64,uas[uua[u]],hs,["business","news","cdn","ads","social","unknown"][(hx%6) as usize]).unwrap(); }
 w.flush().unwrap(); }
