//! Blocking command-line configuration client. GUI clients must use asynchronous I/O.
use crate::config::{Command, Edit, Expected, Request, RequestId, Response, VERSION};
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn connect(path: &Path) -> Result<UnixStream> {
    let stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    Ok(stream)
}
fn send(stream: &mut UnixStream, command: Command) -> Result<()> {
    let mut bytes = serde_json::to_vec(&Request {
        version: VERSION,
        command,
    })?;
    bytes.push(b'\n');
    if bytes.len() > crate::MAX_REQUEST {
        return Err("request exceeds 64 KiB including its JSON envelope".into());
    }
    stream.write_all(&bytes)?;
    Ok(())
}
fn receive(stream: &mut UnixStream) -> Result<Response> {
    let mut bytes = Vec::new();
    BufReader::new(stream.take(u64::try_from(crate::MAX_RESPONSE + 1)?))
        .read_until(b'\n', &mut bytes)?;
    if bytes.len() > crate::MAX_RESPONSE {
        return Err("response exceeds 1 MiB".into());
    }
    let response: Response = serde_json::from_slice(&bytes)?;
    if response.version != VERSION {
        return Err("unsupported configuration response version".into());
    }
    if let Some(error) = &response.error {
        return Err(format!("{} {}: {}", error.code, error.field, error.message).into());
    }
    Ok(response)
}
fn request(path: &Path, command: Command) -> Result<Response> {
    let mut stream = connect(path)?;
    send(&mut stream, command)?;
    receive(&mut stream)
}

/// Executes a version-two command, returning a receipt for asynchronous mutations.
///
/// # Errors
/// Reports command syntax, source size, socket, protocol and server validation errors.
pub fn run(path: &Path, mut arguments: impl Iterator<Item = String>) -> Result<()> {
    let action = arguments.next().unwrap_or_else(|| "get".into());
    let response=match action.as_str(){
        "get"|"inspect"=>request(path,Command::Get)?,
        "capabilities"=>request(path,Command::Capabilities)?,
        "outputs"=>request(path,Command::Outputs)?,
        "status"=>request(path,Command::Status{request_id:RequestId{epoch:arguments.next().ok_or("status needs EPOCH SEQUENCE")?,sequence:arguments.next().ok_or("status needs EPOCH SEQUENCE")?.parse()?}})?,
        "validate"=>request(path,Command::Validate{edit:read_document(arguments.next().ok_or("validate needs a TOML file path")?)?})?,
        "apply"|"patch"|"reset"=>{
            let edit=match action.as_str(){"apply"=>Some(read_document(arguments.next().ok_or("apply needs a TOML file path")?)?),"patch"=>Some(Edit::Patch{fields:serde_json::from_str(&arguments.next().ok_or("patch needs a JSON object of schema paths")?)?}),_=>None};
            let mut save=false;for argument in arguments.by_ref(){if argument!="--save"{return Err(format!("unknown configuration argument {argument:?}").into());}save=true;}
            let mut subscription=connect(path)?;send(&mut subscription,Command::Subscribe)?;
            let subscription_state=receive(&mut subscription)?.result.ok_or("subscription has no result")?;
            let id=RequestId{epoch:subscription_state["client_epoch"].as_str().ok_or("subscription has no client epoch")?.into(),sequence:1};
            let expected:Expected=serde_json::from_value(subscription_state["snapshot"]["identities"].clone())?;
            let command=match edit{Some(edit)=>Command::Apply{request_id:id.clone(),expected,edit,save},None=>Command::Reset{request_id:id.clone(),expected,save}};
            let mut response=request(path,command)?;
            if let Some(result)=&mut response.result{result["request_id"]=serde_json::to_value(id)?;}
            response
        }
        _=>return Err("use config get, capabilities, validate FILE, apply FILE [--save], patch JSON [--save], reset [--save], or status EPOCH SEQUENCE".into()),
    };
    if arguments.next().is_some() {
        return Err("unexpected trailing arguments".into());
    }
    println!("{}", serde_json::to_string_pretty(&response)?);
    Ok(())
}
fn read_document(path: String) -> Result<Edit> {
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(65_537)
        .read_to_string(&mut text)?;
    if text.len() > 65_536 {
        return Err("TOML exceeds 64 KiB".into());
    }
    Ok(Edit::Document { text })
}
