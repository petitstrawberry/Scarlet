//! Native policy construction and explicit subject assignment. Management
//! authority is carried by a close-on-exec capability, never a numeric UID.
use super::*;
use crate::{
    arch::Trapframe,
    library::std::usercopy::copy_from_user,
    object::{KernelObject, handle::SpecialSemantics},
    task::Task,
};
use core::sync::atomic::Ordering;

fn update_array<const N: usize, T>(
    task: &Task,
    pointer: u64,
    count: u64,
    bound: usize,
    mut parse: impl FnMut([u8; N]) -> Result<T, &'static str>,
) -> Result<Vec<T>, &'static str> {
    let count = address(count)?;
    let pointer = address(pointer)?;
    if count > bound {
        return Err("update array bound");
    }
    pointer
        .checked_add(count.checked_mul(N).ok_or("update array overflow")?)
        .ok_or("update pointer overflow")?;
    let mut values = Vec::with_capacity(count);
    for index in 0..count {
        values.push(parse(read::<N>(task, pointer + index * N)?)?);
    }
    Ok(values)
}
pub(crate) fn extend(
    task: &Task,
    handle: usize,
    pointer: usize,
    length: usize,
) -> Result<(), &'static str> {
    let policy = policy_handle(task, handle, true)?;
    if length != 128 && length != 208 && length != 224 {
        return Err("policy update size");
    }
    let spec = read::<128>(task, pointer)?;
    let version = u32_at(&spec, 0);
    if !matches!((version, length), (1, 128) | (2, 208) | (3, 224))
        || u32_at(&spec, 4) != 0
        || spec[112..].iter().any(|byte| *byte != 0)
    {
        return Err("policy update version or reserved fields");
    }
    let labels = update_array::<16, _>(
        task,
        u64_at(&spec, 16),
        u64_at(&spec, 24),
        MAX_LABELS,
        |raw| {
            let length = u32_at(&raw, 4) as usize;
            if length == 0 || length > MAX_LABEL_BYTES {
                return Err("update label length");
            }
            let mut name = alloc::vec![0;length];
            copy_from_user(task, address(u64_at(&raw, 8))?, &mut name)
                .map_err(|_| "update label pointer")?;
            Ok((
                u32_at(&raw, 0),
                String::from_utf8(name).map_err(|_| "update label encoding")?,
            ))
        },
    )?;
    let rules = update_array::<24, _>(
        task,
        u64_at(&spec, 32),
        u64_at(&spec, 40),
        MAX_RULES,
        |raw| {
            if u32_at(&raw, 12) != 0 {
                return Err("update rule flags");
            }
            Ok(Rule {
                source: u32_at(&raw, 0),
                target: u32_at(&raw, 4),
                class: u32_at(&raw, 8),
                permissions: u64_at(&raw, 16),
            })
        },
    )?;
    let transitions = update_array::<16, _>(
        task,
        u64_at(&spec, 48),
        u64_at(&spec, 56),
        MAX_RULES,
        |raw| {
            if u32_at(&raw, 12) != 0 {
                return Err("update transition flags");
            }
            Ok(TransitionRule {
                source: u32_at(&raw, 0),
                target: u32_at(&raw, 4),
                principal: identity::Principal(u32_at(&raw, 8)),
            })
        },
    )?;
    let exec_transitions = update_array::<24, _>(
        task,
        u64_at(&spec, 64),
        u64_at(&spec, 72),
        MAX_RULES,
        |raw| {
            if u64_at(&raw, 16) != 0 {
                return Err("update exec flags");
            }
            Ok(ExecTransitionRule {
                source: u32_at(&raw, 0),
                resource: u32_at(&raw, 4),
                target: u32_at(&raw, 8),
                principal: identity::Principal(u32_at(&raw, 12)),
            })
        },
    )?;
    let create = update_array::<24, _>(
        task,
        u64_at(&spec, 80),
        u64_at(&spec, 88),
        MAX_RULES,
        |raw| {
            if u32_at(&raw, 16) > 1 || u32_at(&raw, 20) != 0 {
                return Err("update file flags");
            }
            Ok(file::CreateRule {
                source: u32_at(&raw, 0),
                parent: u32_at(&raw, 4),
                target: u32_at(&raw, 8),
                kind: u32_at(&raw, 12),
                default: u32_at(&raw, 16) == 1,
            })
        },
    )?;
    let relabel = update_array::<16, _>(
        task,
        u64_at(&spec, 96),
        u64_at(&spec, 104),
        MAX_RULES,
        |raw| {
            Ok(file::RelabelRule {
                source: u32_at(&raw, 0),
                old: u32_at(&raw, 4),
                target: u32_at(&raw, 8),
                kind: u32_at(&raw, 12),
            })
        },
    )?;
    let sets = if version >= 2 {
        parse_set_update(
            task,
            pointer
                .checked_add(128)
                .ok_or("set update address overflow")?,
        )?
    } else {
        sets::Update::default()
    };
    let principal_ranges = if version == 3 {
        let ranges = read::<16>(
            task,
            pointer
                .checked_add(208)
                .ok_or("range update address overflow")?,
        )?;
        update_array::<16, _>(
            task,
            u64_at(&ranges, 0),
            u64_at(&ranges, 8),
            MAX_RULES,
            |raw| {
                Ok(PrincipalRangeTransitionRule {
                    source: u32_at(&raw, 0),
                    target: u32_at(&raw, 4),
                    first: identity::Principal(u32_at(&raw, 8)),
                    last: identity::Principal(u32_at(&raw, 12)),
                })
            },
        )?
    } else {
        Vec::new()
    };
    policy.extend(
        u64_at(&spec, 8),
        update::PolicyUpdate {
            labels,
            rules,
            transitions,
            principal_ranges,
            exec_transitions,
            create,
            relabel,
            sets,
        },
    )?;
    Ok(())
}

fn parse_set_update(task: &Task, pointer: usize) -> Result<sets::Update, &'static str> {
    let spec = read::<80>(task, pointer)?;
    if spec[64..].iter().any(|byte| *byte != 0) {
        return Err("set update reserved fields");
    }
    let selector = |bytes: &[u8], offset: usize| -> Result<sets::Selector, &'static str> {
        match u32_at(bytes, offset) {
            0 => Ok(sets::Selector::Label(u32_at(bytes, offset + 4))),
            1 => Ok(sets::Selector::Set(u32_at(bytes, offset + 4))),
            _ => Err("unknown label selector"),
        }
    };
    let declarations = update_array::<8, _>(
        task,
        u64_at(&spec, 0),
        u64_at(&spec, 8),
        sets::MAX_SETS,
        |raw| {
            if u32_at(&raw, 4) != 0 {
                return Err("set declaration reserved fields");
            }
            Ok(u32_at(&raw, 0))
        },
    )?;
    let members = update_array::<8, _>(
        task,
        u64_at(&spec, 16),
        u64_at(&spec, 24),
        sets::MAX_MEMBERS,
        |raw| Ok((u32_at(&raw, 0), u32_at(&raw, 4))),
    )?;
    let grants = update_array::<32, _>(
        task,
        u64_at(&spec, 32),
        u64_at(&spec, 40),
        MAX_RULES,
        |raw| {
            if u32_at(&raw, 20) != 0 {
                return Err("set grant reserved fields");
            }
            Ok(sets::Grant {
                source: selector(&raw, 0)?,
                target: selector(&raw, 8)?,
                class: u32_at(&raw, 16),
                permissions: u64_at(&raw, 24),
            })
        },
    )?;
    let files = update_array::<40, _>(
        task,
        u64_at(&spec, 48),
        u64_at(&spec, 56),
        MAX_RULES,
        |raw| {
            if u32_at(&raw, 36) != 0 || u32_at(&raw, 32) > 1 {
                return Err("set file flags");
            }
            let action = match u32_at(&raw, 28) {
                1 => sets::FileAction::Create,
                2 => sets::FileAction::Relabel,
                _ => return Err("set file action"),
            };
            Ok(sets::FileRule {
                source: selector(&raw, 0)?,
                origin: selector(&raw, 8)?,
                target: selector(&raw, 16)?,
                kind: u32_at(&raw, 24),
                action,
                different: u32_at(&raw, 32) == 1,
            })
        },
    )?;
    Ok(sets::Update {
        sets: declarations,
        members,
        grants,
        files,
    })
}
pub fn sys_shield_policy_extend(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    extend(&task, tf.get_arg(0), tf.get_arg(1), tf.get_arg(2)).map_or(usize::MAX, |_| 0)
}
pub fn sys_shield_policy_generation(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    (|| -> Result<usize, &'static str> {
        let policy = policy_handle(&task, tf.get_arg(0), false)?;
        crate::library::std::usercopy::copy_to_user(
            &task,
            tf.get_arg(1),
            &policy.generation().to_ne_bytes(),
        )
        .map_err(|_| "generation pointer")?;
        Ok(0)
    })()
    .unwrap_or(usize::MAX)
}

fn insert(task: &Task, cap: PolicyHandle) -> Result<usize, &'static str> {
    insert_object(task, KernelObject::ShieldPolicy(cap))
}
fn insert_object(task: &Task, object: KernelObject) -> Result<usize, &'static str> {
    let handle = task.handle_table.insert(object)?;
    let mut metadata = task
        .handle_table
        .get_metadata(handle)
        .ok_or("handle metadata")?;
    metadata.special_semantics = Some(SpecialSemantics::CloseOnExec);
    task.handle_table.update_metadata(handle, metadata)?;
    Ok(handle as usize)
}
pub fn policy_handle(task: &Task, handle: usize, admin: bool) -> Result<Arc<Policy>, &'static str> {
    match task
        .handle_table
        .get(u32::try_from(handle).map_err(|_| "invalid handle")?)
    {
        Some(KernelObject::ShieldPolicy(cap)) if !admin || cap.administer => Ok(cap.policy),
        _ => Err("policy authority required"),
    }
}
fn can_create(task: &Task) -> bool {
    task.bootstrap_environment.load(Ordering::Acquire)
        || task
            .handle_table
            .active_handles()
            .iter()
            .any(|&h| match task.handle_table.get(h) {
                Some(KernelObject::ShieldPolicyFactory(_)) => true,
                Some(KernelObject::ShieldPolicy(cap)) => cap.administer,
                _ => false,
            })
}

fn acquire_factory(task: &Task) -> Result<usize, &'static str> {
    if !can_create(task) {
        return Err("policy construction authority required");
    }
    insert_object(
        task,
        KernelObject::ShieldPolicyFactory(Arc::new(PolicyFactory { _private: () })),
    )
}

/// Materialize transferable, close-on-exec construction authority. Possession
/// does not satisfy policy_handle() and cannot administer an existing policy.
pub fn sys_shield_policy_factory(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    acquire_factory(&task).unwrap_or(usize::MAX)
}
fn read<const N: usize>(task: &Task, ptr: usize) -> Result<[u8; N], &'static str> {
    let mut bytes = [0; N];
    copy_from_user(task, ptr, &mut bytes).map_err(|_| "invalid pointer")?;
    Ok(bytes)
}
fn u32_at(b: &[u8], n: usize) -> u32 {
    u32::from_le_bytes(b[n..n + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], n: usize) -> u64 {
    u64::from_le_bytes(b[n..n + 8].try_into().unwrap())
}
fn address(value: u64) -> Result<usize, &'static str> {
    usize::try_from(value).map_err(|_| "invalid address")
}

fn create(
    task: &Task,
    labels_ptr: usize,
    labels_count: usize,
    rules_ptr: usize,
    rules_count: usize,
    transitions_ptr: usize,
    transitions_count: usize,
    exec_transitions: Vec<ExecTransitionRule>,
) -> Result<usize, &'static str> {
    if !can_create(task) {
        return Err("policy construction authority required");
    }
    if labels_count == 0
        || labels_count > MAX_LABELS
        || rules_count > MAX_RULES
        || transitions_count > MAX_RULES
    {
        return Err("policy size limit");
    }
    labels_ptr
        .checked_add(labels_count * 16)
        .ok_or("invalid labels pointer")?;
    rules_ptr
        .checked_add(rules_count * 24)
        .ok_or("invalid rules pointer")?;
    transitions_ptr
        .checked_add(transitions_count * 16)
        .ok_or("invalid transitions pointer")?;
    let mut transitions = Vec::with_capacity(transitions_count);
    for i in 0..transitions_count {
        let raw = read::<16>(task, transitions_ptr + i * 16)?;
        if u32_at(&raw, 12) != 0 {
            return Err("unsupported transition flags");
        }
        transitions.push(TransitionRule {
            source: u32_at(&raw, 0),
            target: u32_at(&raw, 4),
            principal: identity::Principal(u32_at(&raw, 8)),
        });
    }
    let mut labels = Vec::with_capacity(labels_count);
    for i in 0..labels_count {
        let raw = read::<16>(task, labels_ptr + i * 16)?;
        let size = u32_at(&raw, 4) as usize;
        if size == 0 || size > MAX_LABEL_BYTES {
            return Err("label size limit");
        }
        let mut name = alloc::vec![0;size];
        copy_from_user(task, address(u64_at(&raw, 8))?, &mut name)
            .map_err(|_| "invalid label pointer")?;
        labels.push((
            u32_at(&raw, 0),
            String::from_utf8(name).map_err(|_| "label is not UTF-8")?,
        ));
    }
    let mut rules = Vec::with_capacity(rules_count);
    for i in 0..rules_count {
        let raw = read::<24>(task, rules_ptr + i * 24)?;
        if u32_at(&raw, 12) != 0 {
            return Err("unsupported rule flags");
        }
        rules.push(Rule {
            source: u32_at(&raw, 0),
            target: u32_at(&raw, 4),
            class: u32_at(&raw, 8),
            permissions: u64_at(&raw, 16),
        });
    }
    insert(
        task,
        PolicyHandle {
            policy: Policy::with_exec_transitions(labels, rules, transitions, exec_transitions)?,
            administer: true,
        },
    )
}
pub fn apply(task: &Task, handle: usize, label: usize) -> Result<(), &'static str> {
    let policy = policy_handle(task, handle, true)?;
    let subject = policy.subject(u32::try_from(label).map_err(|_| "invalid label")?)?;
    if !task.can_replace_exec_image() {
        return Err("subject assignment requires an exclusive single-threaded process");
    }
    *task.security_subject.write() = Some(subject);
    Ok(())
}
pub fn sys_shield_policy_create(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    create(
        &task,
        tf.get_arg(0),
        tf.get_arg(1),
        tf.get_arg(2),
        tf.get_arg(3),
        0,
        0,
        Vec::new(),
    )
    .unwrap_or(usize::MAX)
}
pub fn sys_shield_policy_create_with_transitions(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    create(
        &task,
        tf.get_arg(0),
        tf.get_arg(1),
        tf.get_arg(2),
        tf.get_arg(3),
        tf.get_arg(4),
        tf.get_arg(5),
        Vec::new(),
    )
    .unwrap_or(usize::MAX)
}
/// No management capability is needed here: the immutable policy explicitly
/// delegates this particular transition. Both policy and current subject are
/// rechecked at use; open descriptors confer no label-changing authority.
pub fn transition(task: &Task, policy: &Arc<Policy>, target: u32) -> Result<(), &'static str> {
    if !task.can_replace_exec_image() {
        return Err("transition requires exclusive single-threaded task");
    }
    let credentials = task.credentials.read();
    let mut current = task.security_subject.write();
    let subject = current.as_ref().ok_or("task has no subject")?;
    if !Arc::ptr_eq(subject.policy(), policy) {
        return Err("foreign transition policy");
    }
    let next = subject.transition(target, &credentials)?;
    *current = Some(next);
    Ok(())
}

pub fn sys_shield_reserve_exec(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    (|| -> Result<(), &'static str> {
        let policy = policy_handle(&task, tf.get_arg(0), false)?;
        crate::shield::exec_transition::reserve(
            &task,
            &policy,
            u32::try_from(tf.get_arg(1)).map_err(|_| "invalid label")?,
        )
    })()
    .map_or(usize::MAX, |_| 0)
}
pub fn sys_shield_clear_exec(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    crate::shield::exec_transition::cancel(&task).map_or(usize::MAX, |_| 0)
}
pub fn sys_shield_constrain_information(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    let Ok(flags) = u32::try_from(tf.get_arg(0)) else {
        return usize::MAX;
    };
    crate::shield::information::constrain(&task, flags).map_or(usize::MAX, |_| 0)
}
pub fn sys_shield_information(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    crate::shield::information::constraints(&task) as usize
}

pub fn sys_shield_transition(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    let handle = tf.get_arg(0);
    let target = tf.get_arg(1);
    tf.increment_pc_next(&task);
    policy_handle(&task, handle, false)
        .and_then(|policy| {
            transition(
                &task,
                &policy,
                u32::try_from(target).map_err(|_| "invalid label")?,
            )
        })
        .map_or(usize::MAX, |_| 0)
}

pub fn sys_shield_policy_current(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    let subject = task.security_subject.read().clone();
    subject
        .and_then(|s| {
            insert(
                &task,
                PolicyHandle {
                    policy: s.policy,
                    administer: false,
                },
            )
            .ok()
        })
        .unwrap_or(usize::MAX)
}
pub fn sys_shield_apply(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    apply(&task, tf.get_arg(0), tf.get_arg(1)).map_or(usize::MAX, |_| 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test_case]
    fn policy_factory_delegates_creation_without_existing_policy_management() {
        use crate::library::std::usercopy::copy_to_user;
        let issuer = Task::new("factory-issuer".into(), 0, crate::task::TaskType::User);
        assert!(acquire_factory(&issuer).is_err());
        issuer.bootstrap_environment.store(true, Ordering::Release);
        let issued = acquire_factory(&issuer).unwrap() as u32;
        let (object, metadata) = issuer.handle_table.clone_for_dup(issued).unwrap();
        assert_eq!(
            metadata.special_semantics,
            Some(SpecialSemantics::CloseOnExec)
        );

        let mut task = Task::new("factory-recipient".into(), 0, crate::task::TaskType::User);
        task.set_id(60034);
        let factory = task.handle_table.insert(object).unwrap();
        task.handle_table
            .update_metadata(factory, metadata)
            .unwrap();
        issuer.handle_table.remove(issued).unwrap();
        assert!(can_create(&task));
        assert!(policy_handle(&task, factory as usize, false).is_err());
        assert!(apply(&task, factory as usize, 1).is_err());
        let host_policy = Policy::new(alloc::vec![(1, "host".into())], Vec::new()).unwrap();
        let query = insert(
            &task,
            PolicyHandle {
                policy: host_policy.clone(),
                administer: false,
            },
        )
        .unwrap();
        assert!(policy_handle(&task, query, true).is_err());

        let base = crate::environment::USER_STACK_END - crate::environment::PAGE_SIZE;
        task.allocate_stack_pages(base, 1).unwrap();
        let name = base + 16;
        let mut label = [0u8; 16];
        label[..4].copy_from_slice(&1u32.to_ne_bytes());
        label[4..8].copy_from_slice(&3u32.to_ne_bytes());
        label[8..].copy_from_slice(&(name as u64).to_ne_bytes());
        copy_to_user(&task, base, &label).unwrap();
        copy_to_user(&task, name, b"new").unwrap();
        let created = create(&task, base, 1, 0, 0, 0, 0, Vec::new()).unwrap();
        let new_policy = policy_handle(&task, created, true).unwrap();
        assert!(!Arc::ptr_eq(&new_policy, &host_policy));
        assert_eq!(host_policy.subject(1).unwrap().name(), "host");
        assert_eq!(new_policy.subject(1).unwrap().name(), "new");
        assert!(task.security_subject.read().is_none());

        let exec_handles = task.handle_table.deep_clone();
        exec_handles.remove_close_on_exec();
        assert!(exec_handles.get(factory).is_none());
        task.handle_table.remove(created as u32).unwrap();
        task.handle_table.remove(factory).unwrap();
        assert!(!can_create(&task));
        assert!(acquire_factory(&task).is_err());
    }

    #[test_case]
    fn security_query_capability_cannot_assign_labels_or_construct_policy() {
        let task = crate::task::new_user_task("security-test".into(), 1);
        let policy = Policy::new(alloc::vec![(1, "subject".into())], Vec::new()).unwrap();
        let h = insert(
            &task,
            PolicyHandle {
                policy: policy.clone(),
                administer: false,
            },
        )
        .unwrap();
        assert!(apply(&task, h, 1).is_err());
        assert!(derive_file_persistence(&task, h, usize::MAX).is_err());
        assert!(!can_create(&task));
        let h = insert(
            &task,
            PolicyHandle {
                policy,
                administer: true,
            },
        )
        .unwrap();
        assert!(can_create(&task));
        assert!(apply(&task, h, 2).is_err());
        assert!(task.security_subject.read().is_none());
        apply(&task, h, 1).unwrap();
        assert_eq!(
            task.security_subject.read().as_ref().unwrap().name(),
            "subject"
        );
        let image = task.new_exec_image();
        assert!(
            image
                .security_subject
                .read()
                .as_ref()
                .unwrap()
                .same_identity(task.security_subject.read().as_ref().unwrap())
        );
        assert_eq!(
            task.handle_table
                .get_metadata(h as u32)
                .unwrap()
                .special_semantics,
            Some(SpecialSemantics::CloseOnExec)
        );
    }

    #[test_case]
    fn file_persistence_derives_a_management_policy_with_a_nonzero_domain() {
        use crate::library::std::usercopy::copy_to_user;
        use alloc::vec;
        let mut task = Task::new("file-persistence".into(), 0, crate::task::TaskType::User);
        task.set_id(60033);
        let base = crate::environment::USER_STACK_END - crate::environment::PAGE_SIZE;
        task.allocate_stack_pages(base, 1).unwrap();
        let domain = [0x6d; 16];
        copy_to_user(&task, base, &domain).unwrap();
        let policy = Policy::new(vec![(1, "subject".into())], Vec::new()).unwrap();
        let admin = insert(
            &task,
            PolicyHandle {
                policy,
                administer: true,
            },
        )
        .unwrap();
        let derived = derive_file_persistence(&task, admin, base).unwrap();
        let Some(KernelObject::ShieldPolicy(cap)) = task.handle_table.get(derived as u32) else {
            panic!("file persistence did not return a policy capability");
        };
        assert!(cap.administer);
        assert_eq!(cap.policy.file_persistence_domain(), Some(domain));
        assert_eq!(
            task.handle_table
                .get_metadata(derived as u32)
                .unwrap()
                .special_semantics,
            Some(SpecialSemantics::CloseOnExec)
        );
        copy_to_user(&task, base, &[0u8; 16]).unwrap();
        assert!(derive_file_persistence(&task, admin, base).is_err());
    }
}

/// Extended immutable policy specification: eight u64 pointer/count fields.
pub fn sys_shield_policy_create_exec(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    let pointer = tf.get_arg(0);
    let length = tf.get_arg(1);
    tf.increment_pc_next(&task);
    (|| {
        if !can_create(&task) || length != 64 {
            return Err("invalid exec policy request");
        }
        let spec = read::<64>(&task, pointer)?;
        let fields: Vec<usize> = (0..8)
            .map(|i| address(u64_at(&spec, i * 8)))
            .collect::<Result<_, _>>()?;
        if fields[7] > MAX_RULES {
            return Err("exec rule bound");
        }
        fields[6]
            .checked_add(fields[7] * 24)
            .ok_or("exec rule pointer overflow")?;
        let mut rules = Vec::with_capacity(fields[7]);
        for i in 0..fields[7] {
            let rule = read::<24>(&task, fields[6] + i * 24)?;
            if u64_at(&rule, 16) != 0 {
                return Err("exec rule reserved bits");
            }
            rules.push(ExecTransitionRule {
                source: u32_at(&rule, 0),
                resource: u32_at(&rule, 4),
                target: u32_at(&rule, 8),
                principal: identity::Principal(u32_at(&rule, 12)),
            });
        }
        create(
            &task, fields[0], fields[1], fields[2], fields[3], fields[4], fields[5], rules,
        )
    })()
    .unwrap_or(usize::MAX)
}

pub fn bind_file(
    task: &Task,
    policy_handle_id: usize,
    file: usize,
    label: usize,
) -> Result<(), &'static str> {
    let policy = policy_handle(task, policy_handle_id, true)?;
    let object = task
        .handle_table
        .get(u32::try_from(file).map_err(|_| "file handle")?)
        .ok_or("file handle")?;
    let file = object
        .as_file()
        .and_then(|file| {
            file.as_any()
                .downcast_ref::<crate::fs::vfs_v2::core::VfsFileObject>()
        })
        .ok_or("retained VFS file required")?;
    policy.bind_resource(
        file.get_vfs_entry().node(),
        u32::try_from(label).map_err(|_| "resource label")?,
    )
}
pub fn sys_shield_bind_file(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    bind_file(&task, tf.get_arg(0), tf.get_arg(1), tf.get_arg(2)).map_or(usize::MAX, |_| 0)
}

/// Construct a new policy identity from an administrator-owned immutable blueprint.
pub fn sys_shield_file_policy(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    (|| -> Result<usize, &'static str> {
        let policy = policy_handle(&task, tf.get_arg(0), true)?;
        if tf.get_arg(2) != 40 {
            return Err("file policy specification size");
        }
        let raw = read::<40>(&task, tf.get_arg(1))?;
        let flags = u32_at(&raw, 4);
        if flags & !scarlet_abi::shield::ENFORCE_NATIVE_ACCESS != 0 {
            return Err("file policy flags");
        }
        let create_count = address(u64_at(&raw, 16))?;
        let relabel_count = address(u64_at(&raw, 32))?;
        if create_count > MAX_RULES || relabel_count > MAX_RULES {
            return Err("file rule bound");
        }
        let create_ptr = address(u64_at(&raw, 8))?;
        let relabel_ptr = address(u64_at(&raw, 24))?;
        create_ptr
            .checked_add(create_count * 24)
            .ok_or("create pointer overflow")?;
        relabel_ptr
            .checked_add(relabel_count * 16)
            .ok_or("relabel pointer overflow")?;
        let mut create = Vec::with_capacity(create_count);
        let mut relabel = Vec::with_capacity(relabel_count);
        for index in 0..create_count {
            let record = read::<24>(&task, create_ptr + index * 24)?;
            let flags = u32_at(&record, 16);
            if flags > 1 || u32_at(&record, 20) != 0 {
                return Err("file create flags");
            }
            create.push(file::CreateRule {
                source: u32_at(&record, 0),
                parent: u32_at(&record, 4),
                target: u32_at(&record, 8),
                kind: u32_at(&record, 12),
                default: flags == 1,
            });
        }
        for index in 0..relabel_count {
            let record = read::<16>(&task, relabel_ptr + index * 16)?;
            relabel.push(file::RelabelRule {
                source: u32_at(&record, 0),
                old: u32_at(&record, 4),
                target: u32_at(&record, 8),
                kind: u32_at(&record, 12),
            });
        }
        let default = u32_at(&raw, 0);
        insert(
            &task,
            PolicyHandle {
                policy: policy.derive_file_policy(
                    (default != 0).then_some(default),
                    create,
                    relabel,
                    flags != 0,
                )?,
                administer: true,
            },
        )
    })()
    .unwrap_or(usize::MAX)
}

fn derive_file_persistence(
    task: &Task,
    handle: usize,
    domain_ptr: usize,
) -> Result<usize, &'static str> {
    let policy = policy_handle(task, handle, true)?;
    let domain = read::<16>(task, domain_ptr)?;
    let derived = policy.with_file_persistence(domain)?;
    insert(
        task,
        PolicyHandle {
            policy: derived,
            administer: true,
        },
    )
}

/// Derive a fresh management capability whose file labels use a stable
/// 16-byte domain shared with the filesystem metadata backend.
pub fn sys_shield_file_persistence(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    derive_file_persistence(&task, tf.get_arg(0), tf.get_arg(1)).unwrap_or(usize::MAX)
}

pub fn sys_shield_creation_label(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    let Ok(target) = u32::try_from(tf.get_arg(0)) else {
        return usize::MAX;
    };
    file::select_creation_label(&task, (target != 0).then_some(target)).map_or(usize::MAX, |_| 0)
}

pub fn sys_shield_relabel_file(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    (|| -> Result<(), &'static str> {
        let policy = policy_handle(&task, tf.get_arg(0), false)?;
        let object = task
            .handle_table
            .get(u32::try_from(tf.get_arg(1)).map_err(|_| "file handle")?)
            .ok_or("file handle")?;
        let file = object
            .as_file()
            .and_then(|file| {
                file.as_any()
                    .downcast_ref::<crate::fs::vfs_v2::core::VfsFileObject>()
            })
            .ok_or("retained VFS file required")?;
        let node = file.get_vfs_entry().node();
        if node
            .filesystem()
            .and_then(|weak| weak.upgrade())
            .is_none_or(|fs| fs.is_read_only())
        {
            return Err("resource filesystem is read-only or gone");
        }
        let subject = task
            .security_subject
            .read()
            .clone()
            .ok_or("subject missing")?;
        policy.relabel_file(
            &subject,
            node.as_ref(),
            u32::try_from(tf.get_arg(2)).map_err(|_| "file label")?,
        )
    })()
    .map_or(usize::MAX, |_| 0)
}

pub fn sys_shield_socket_creation_label(tf: &mut Trapframe) -> usize {
    let task = crate::task::mytask().unwrap();
    let target = tf.get_arg(0);
    tf.increment_pc_next(&task);
    let Ok(target) = u32::try_from(target) else {
        return usize::MAX;
    };
    socket::select(&task, (target != 0).then_some(target)).map_or(usize::MAX, |_| 0)
}

#[cfg(test)]
mod update_tests {
    use super::*;
    use alloc::vec;
    #[test_case]
    fn principal_range_update_abi_requires_authority_and_validates_the_complete_batch() {
        use crate::library::std::usercopy::copy_to_user;
        use scarlet_abi::shield::*;
        fn bytes<T>(value: &T) -> &[u8] {
            unsafe {
                core::slice::from_raw_parts(
                    value as *const T as *const u8,
                    core::mem::size_of::<T>(),
                )
            }
        }
        let mut task = Task::new("policy-ranges".into(), 0, crate::task::TaskType::User);
        task.set_id(60033);
        let base = crate::environment::USER_STACK_END - crate::environment::PAGE_SIZE;
        task.allocate_stack_pages(base, 1).unwrap();
        let policy = Policy::new(vec![(1, "parent".into()), (2, "child".into())], vec![]).unwrap();
        let admin = insert(
            &task,
            PolicyHandle {
                policy: policy.clone(),
                administer: true,
            },
        )
        .unwrap();
        let readonly = insert(
            &task,
            PolicyHandle {
                policy: policy.clone(),
                administer: false,
            },
        )
        .unwrap();
        let mut spec = RawPolicyUpdateWithPrincipalRanges {
            base: RawPolicyUpdateWithSets {
                base: RawPolicyUpdate {
                    version: 3,
                    expected_generation: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
            principal_ranges: (base + 256) as u64,
            principal_range_count: 1,
        };
        let mut range = RawPrincipalRangeTransition {
            source: 1,
            target: 2,
            first: 100,
            last: 199,
        };
        copy_to_user(&task, base, bytes(&spec)).unwrap();
        copy_to_user(&task, base + 256, bytes(&range)).unwrap();
        assert!(extend(&task, readonly, base, 224).is_err());
        assert!(extend(&task, admin, base, 208).is_err());
        range.first = 200;
        copy_to_user(&task, base + 256, bytes(&range)).unwrap();
        assert!(extend(&task, admin, base, 224).is_err());
        assert_eq!(policy.generation(), 1);
        range.first = 100;
        copy_to_user(&task, base + 256, bytes(&range)).unwrap();
        extend(&task, admin, base, 224).unwrap();
        assert_eq!(policy.generation(), 2);
        assert!(extend(&task, admin, base, 224).is_err());
        spec.base.base.expected_generation = 2;
        spec.principal_range_count = MAX_RULES as u64 + 1;
        copy_to_user(&task, base, bytes(&spec)).unwrap();
        assert!(extend(&task, admin, base, 224).is_err());
        assert_eq!(policy.generation(), 2);
    }
    #[test_case]
    fn set_update_abi_is_atomic_bounded_and_requires_management_authority() {
        use crate::library::std::usercopy::copy_to_user;
        use scarlet_abi::shield::*;
        fn bytes<T>(value: &T) -> &[u8] {
            // The test uses initialized fixed-width records with no padding.
            unsafe {
                core::slice::from_raw_parts(
                    value as *const T as *const u8,
                    core::mem::size_of::<T>(),
                )
            }
        }
        let mut task = Task::new("policy-sets".into(), 0, crate::task::TaskType::User);
        task.set_id(60032);
        let base = crate::environment::USER_STACK_END - crate::environment::PAGE_SIZE;
        task.allocate_stack_pages(base, 1).unwrap();
        let policy = Policy::new(vec![(1, "source".into()), (2, "target".into())], vec![])
            .unwrap()
            .with_file_rules(Some(1), vec![], vec![])
            .unwrap();
        let admin = insert(
            &task,
            PolicyHandle {
                policy: policy.clone(),
                administer: true,
            },
        )
        .unwrap();
        let readonly = insert(
            &task,
            PolicyHandle {
                policy: policy.clone(),
                administer: false,
            },
        )
        .unwrap();
        let mut spec = RawPolicyUpdateWithSets {
            base: RawPolicyUpdate {
                version: 2,
                expected_generation: 1,
                ..Default::default()
            },
            sets: (base + 256) as u64,
            set_count: 1,
            members: (base + 272) as u64,
            member_count: 1,
            set_grants: (base + 288) as u64,
            set_grant_count: 1,
            set_files: (base + 336) as u64,
            set_file_count: 1,
            ..Default::default()
        };
        let set = RawLabelSet { id: 9, reserved: 0 };
        let member = RawSetMember { set: 9, label: 1 };
        let mut grant = RawSetGrant {
            source: RawLabelSelector::set(9),
            target: RawLabelSelector::label(2),
            class: 1,
            reserved: 0,
            permissions: 2,
        };
        let file = RawSetFileRule {
            source: RawLabelSelector::set(9),
            origin: RawLabelSelector::label(1),
            target: RawLabelSelector::label(2),
            kind: 1,
            action: 1,
            flags: 0,
            reserved: 0,
        };
        for (offset, data) in [
            (0, bytes(&spec)),
            (256, bytes(&set)),
            (272, bytes(&member)),
            (288, bytes(&grant)),
            (336, bytes(&file)),
        ] {
            copy_to_user(&task, base + offset, data).unwrap();
        }
        assert!(extend(&task, readonly, base, 208).is_err());
        assert!(extend(&task, admin, base, 128).is_err());
        grant.source.kind = 2;
        copy_to_user(&task, base + 288, bytes(&grant)).unwrap();
        assert!(extend(&task, admin, base, 208).is_err());
        assert_eq!(policy.generation(), 1);
        assert_eq!(policy.allowed(1, 2, 1), 0);
        grant.source.kind = 1;
        copy_to_user(&task, base + 288, bytes(&grant)).unwrap();
        extend(&task, admin, base, 208).unwrap();
        assert_eq!(policy.generation(), 2);
        assert_eq!(policy.allowed(1, 2, 1), 2);
        assert!(extend(&task, admin, base, 208).is_err());
        spec.base.expected_generation = 2;
        spec.member_count = MAX_SET_MEMBERS as u64 + 1;
        copy_to_user(&task, base, bytes(&spec)).unwrap();
        assert!(extend(&task, admin, base, 208).is_err());
        assert_eq!(policy.generation(), 2);
    }
    #[test_case]
    fn update_requires_the_admin_capability_and_copies_the_whole_batch_before_publication() {
        use crate::library::std::usercopy::copy_to_user;
        let mut task = Task::new("policy-update".into(), 0, crate::task::TaskType::User);
        task.set_id(60031);
        let base = crate::environment::USER_STACK_END - crate::environment::PAGE_SIZE;
        task.allocate_stack_pages(base, 1).unwrap();
        let policy = Policy::new(vec![(1, "manager".into())], vec![]).unwrap();
        let admin = insert(
            &task,
            PolicyHandle {
                policy: policy.clone(),
                administer: true,
            },
        )
        .unwrap();
        let readonly = insert(
            &task,
            PolicyHandle {
                policy: policy.clone(),
                administer: false,
            },
        )
        .unwrap();
        assert!(matches!(
            task.handle_table
                .get_metadata(admin as u32)
                .unwrap()
                .special_semantics,
            Some(SpecialSemantics::CloseOnExec)
        ));
        assert!(extend(&task, readonly, usize::MAX, 128).is_err());
        let mut spec = [0u8; 128];
        spec[..4].copy_from_slice(&1u32.to_ne_bytes());
        spec[8..16].copy_from_slice(&1u64.to_ne_bytes());
        spec[16..24].copy_from_slice(&((base + 256) as u64).to_ne_bytes());
        spec[24..32].copy_from_slice(&1u64.to_ne_bytes());
        let mut label = [0u8; 16];
        label[..4].copy_from_slice(&2u32.to_ne_bytes());
        label[4..8].copy_from_slice(&3u32.to_ne_bytes());
        label[8..].copy_from_slice(&((base + 512) as u64).to_ne_bytes());
        copy_to_user(&task, base + 256, &label).unwrap();
        copy_to_user(&task, base + 512, b"app").unwrap();
        spec[112] = 1;
        copy_to_user(&task, base, &spec).unwrap();
        assert!(extend(&task, admin, base, 128).is_err());
        assert!(policy.label(2).is_none());
        assert_eq!(policy.generation(), 1);
        spec[112] = 0;
        spec[104..112].copy_from_slice(&1u64.to_ne_bytes());
        spec[96..104].copy_from_slice(&u64::MAX.to_ne_bytes());
        copy_to_user(&task, base, &spec).unwrap();
        assert!(extend(&task, admin, base, 128).is_err());
        assert!(policy.label(2).is_none());
        spec[96..112].fill(0);
        copy_to_user(&task, base, &spec).unwrap();
        extend(&task, admin, base, 128).unwrap();
        assert_eq!(policy.generation(), 2);
        assert_eq!(policy.label(2).as_deref(), Some("app"));
        assert!(extend(&task, admin, base, 128).is_err());
        assert_eq!(policy.generation(), 2);
        assert_eq!(
            policy_handle(&task, readonly, false).unwrap().generation(),
            2
        );
    }
}

/// Operates on the retained inode so a concurrent rename cannot retarget an edit.
pub fn sys_shield_file_acl(tf: &mut Trapframe) -> usize {
    use crate::fs::vfs_v2::{
        core::VfsFileObject,
        xattr::{Error, SetMode},
    };
    use scarlet_abi::shield::{ACL_MAX_ENTRIES, FILE_ACCESS_ACL};
    let Some(task) = crate::task::mytask() else {
        return usize::MAX;
    };
    tf.increment_pc_next(&task);
    let result = (|| -> Result<usize, i32> {
        let handle = u32::try_from(tf.get_arg(0)).map_err(|_| 9)?;
        let object = task.handle_table.get(handle).ok_or(9)?;
        let file = object
            .as_file()
            .and_then(|f| f.as_any().downcast_ref::<VfsFileObject>())
            .ok_or(95)?;
        let node = file.get_vfs_entry().node();
        let address = tf.get_arg(2);
        let size = tf.get_arg(3);
        let errno = |e| match e {
            Error::Unsupported => 95,
            Error::Missing => 61,
            Error::PermissionDenied => 13,
            Error::InvalidName => 22,
            Error::TooLarge => 7,
            Error::NoSpace => 28,
            Error::Exists => 17,
            Error::Io => 5,
        };
        if tf.get_arg(1) != 0
            && (node
                .filesystem()
                .and_then(|f| f.upgrade())
                .is_some_and(|f| f.is_read_only())
                || !file.get_mount_point().restrictions.allows_writes())
        {
            return Err(30);
        }
        match tf.get_arg(1) {
            0 => {
                let bytes = match node.get_xattr(FILE_ACCESS_ACL) {
                    Ok(value) => value,
                    Err(Error::Missing) => return Ok(0),
                    Err(e) => return Err(errno(e)),
                };
                if size != 0 {
                    if size < bytes.len() {
                        return Err(34);
                    }
                    crate::library::std::usercopy::copy_to_user(&task, address, &bytes)
                        .map_err(|_| 14)?;
                }
                Ok(bytes.len())
            }
            1 => {
                if size > ACL_MAX_ENTRIES * 8 {
                    return Err(7);
                }
                let mut value = alloc::vec![0; size];
                copy_from_user(&task, address, &mut value).map_err(|_| 14)?;
                node.set_xattr(FILE_ACCESS_ACL, &value, SetMode::Upsert)
                    .map_err(errno)?;
                Ok(0)
            }
            2 if size == 0 => {
                node.remove_xattr(FILE_ACCESS_ACL).map_err(errno)?;
                Ok(0)
            }
            _ => Err(22),
        }
    })();
    result.unwrap_or_else(|e| (-(e as isize)) as usize)
}

pub fn sys_enter_user_session(tf: &mut Trapframe) -> usize {
    enter_session(tf, 0)
}

pub fn sys_enter_granted_session(tf: &mut Trapframe) -> usize {
    match u32::try_from(tf.get_arg(4)) {
        Ok(authority) => enter_session(tf, authority),
        Err(_) => {
            tf.increment_pc_next(&crate::task::mytask().unwrap());
            usize::MAX
        }
    }
}

fn enter_session(tf: &mut Trapframe, authority: u32) -> usize {
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    let result = (|| -> Option<()> {
        if !task.can_replace_exec_image() {
            return None;
        }
        let uid = u32::try_from(tf.get_arg(0)).ok()?;
        let gid = u32::try_from(tf.get_arg(1)).ok()?;
        let count = tf.get_arg(3);
        if count > identity::MAX_GROUPS {
            return None;
        }
        let mut bytes = alloc::vec![0; count * 4];
        if count != 0 {
            copy_from_user(&task, tf.get_arg(2), &mut bytes).ok()?;
        }
        let groups = bytes
            .chunks_exact(4)
            .map(|word| identity::Group(u32::from_ne_bytes(word.try_into().unwrap())))
            .collect();
        task.credentials
            .write()
            .enter_granted_session(
                identity::Principal(uid),
                identity::Group(gid),
                groups,
                authority,
            )
            .ok()?;
        // Only the terminal streams cross the login boundary. This includes
        // handles that the caller explicitly inherited without close-on-exec.
        for handle in task.handle_table.active_handles() {
            if handle > 2 {
                task.handle_table.remove(handle);
            }
        }
        task.bootstrap_environment.store(false, Ordering::Release);
        Some(())
    })();
    result.map_or(usize::MAX, |_| 0)
}

pub fn sys_inode_access(tf: &mut Trapframe) -> usize {
    use crate::fs::vfs_v2::core::VfsFileObject;
    let task = crate::task::mytask().unwrap();
    tf.increment_pc_next(&task);
    let result = (|| -> Option<()> {
        let object = task.handle_table.get(tf.get_arg(0).try_into().ok()?)?;
        let file = object.as_file()?.as_any().downcast_ref::<VfsFileObject>()?;
        let security = file.get_vfs_entry().node().inode_security().ok()??;
        let fields = [
            security.access.owner.principal.0,
            security.access.owner.group.0,
            security.access.mode,
            u32::from(security.acl.is_some()),
        ];
        let mut bytes = [0u8; 16];
        for (dest, field) in bytes.chunks_exact_mut(4).zip(fields) {
            dest.copy_from_slice(&field.to_ne_bytes());
        }
        crate::library::std::usercopy::copy_to_user(&task, tf.get_arg(1), &bytes).ok()
    })();
    result.map_or(usize::MAX, |_| 0)
}
